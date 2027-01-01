//! Lower the Go AST to a `fusevm::Chunk`.
//!
//! There is no bespoke VM or Go runtime here: statements and expressions emit
//! fusevm ops (`LoadInt`, `Add`, `GetVar`, `JumpIfFalse`, `Call`, …) through a
//! `ChunkBuilder`, and fusevm runs the chunk on its three-tier Cranelift JIT.
//!
//! `func main`'s body runs in the global scope (variables addressed by name via
//! `GetVar`/`SetVar`). Every other `func` is lowered to a subroutine, emitted
//! after `main` and jumped over; its locals live in call-frame slots
//! (`GetSlot`/`SetSlot`) so recursion never clobbers a caller's variables. Calls
//! resolve by name index through `Op::Call`.
//!
//! Go's `/` truncates for integer operands and divides as floating point
//! otherwise; the compiler tracks each value's static numeric type and appends
//! `Op::TruncInt` only for `int ÷ int`. String `+` (concatenation) and string
//! ordering are dispatched at runtime through the strict numeric hook installed
//! by [`crate::host`].

use crate::ast::*;
use crate::host;
use std::collections::{HashMap, HashSet};

use fusevm::{Chunk, ChunkBuilder, Op, Value};

/// The hidden local holding a function invocation's defer-frame handle
/// ([`host::GDEFER_ENTER`]). A local rather than host state, so goroutines that
/// interleave on the one thread each drain their own deferred calls.
const DEFER_FRAME: &str = "$defers";

/// The globals holding the channel a nil one stands for in a `select` receive
/// case and in a send case. They are two because a receive and a send on one
/// channel would meet; nothing ever sends on the first or receives on the
/// second.
const NIL_RECV_CHAN: &str = "$nilrecv";
const NIL_SEND_CHAN: &str = "$nilsend";

/// The static numeric category of a value — drives `/` truncation and the
/// choice between numeric and string comparison ops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumType {
    Int,
    Float,
    Str,
    Bool,
    Unknown,
}

/// The bit width and signedness of a Go integer type narrower than 64 bits —
/// the ones whose arithmetic wraps somewhere other than where `Value::Int`
/// (an `i64`) already wraps. `int` / `int64` / `uint64` / `uintptr` are 64-bit,
/// so 64-bit two's-complement wrapping is already Go's answer for them.
fn int_width(ty: &str) -> Option<(u32, bool)> {
    Some(match ty {
        "int8" => (8, true),
        "int16" => (16, true),
        "int32" | "rune" => (32, true),
        "uint8" | "byte" => (8, false),
        "uint16" => (16, false),
        "uint32" => (32, false),
        _ => return None,
    })
}

/// Whether `for … range x` over a value of static type `ty` walks the index
/// sequence `0 … n-1`.
///
/// A slice, a fixed-size array and — since Go 1.22 — an integer all do. A map
/// does not: its keys are its own values. Neither does a string: `range` walks
/// it by rune, so the keys are the byte offsets each rune *starts* at, which
/// skip the continuation bytes of every multi-byte one.
///
/// An empty `ty` is an unknown static type rather than a claim about the
/// value, so it answers `false` and takes the general path.
fn integer_keyed_range(ty: &str) -> bool {
    ty.starts_with("[]") || array_elem_ty(ty).is_some() || int_range_ty(ty)
}

/// Whether `ty` is one of the integer types Go 1.22's `for i := range n`
/// accepts, whose iteration count is the value itself rather than a length.
fn int_range_ty(ty: &str) -> bool {
    matches!(ty, "int" | "int64" | "uint" | "uint64" | "uintptr") || int_width(ty).is_some()
}

/// Whether `ty` is one of Go's unsigned 64-bit integer types. They are the
/// widths `Value::Int` (an `i64`) holds bit-identically but *reads* differently:
/// every operation that consults the sign bit needs an unsigned form.
fn is_uint64_ty(ty: &str) -> bool {
    matches!(ty, "uint64" | "uint" | "uintptr")
}

/// Whether `ty` is a sized integer type that `Value::Int` represents but `%T`
/// must not call `int`.
///
/// Every one of these is an `i64` at run time — [`int_width`] already makes the
/// *arithmetic* wrap at the right bit — so the width survives in the static type
/// alone. `%T` is the one verb that reads it, which is why the name is attached
/// only at a `fmt` argument position (see `Compiler::sized_int_box_spec`) and
/// never enters the value flow.
///
/// `int` is excluded because `%T` already prints it, and the unsigned 64-bit
/// types are excluded because [`is_uint64_ty`] tags them through `GU64_BOX`,
/// which carries their *signedness* as well as their name.
fn is_sized_int_ty(ty: &str) -> bool {
    matches!(
        ty,
        "int8" | "int16" | "int32" | "int64" | "uint8" | "uint16" | "uint32" | "byte" | "rune"
    )
}

/// The [`host::u64_op`] code for an operator whose result depends on the sign
/// bit, or `None` for the ones two's complement already makes signedness-blind
/// (`+ - * << & | ^ &^`) and for the operators that are not arithmetic at all.
fn u64_op_code(op: BinOp) -> Option<i64> {
    Some(match op {
        BinOp::Div => host::u64_op::DIV,
        BinOp::Mod => host::u64_op::MOD,
        BinOp::Shr => host::u64_op::SHR,
        BinOp::Lt => host::u64_op::LT,
        BinOp::Le => host::u64_op::LE,
        BinOp::Gt => host::u64_op::GT,
        BinOp::Ge => host::u64_op::GE,
        _ => return None,
    })
}

/// Map a Go type name to its numeric category.
fn numtype_of_ty(ty: &str) -> NumType {
    match ty {
        "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16" | "uint32"
        | "uint64" | "byte" | "rune" | "uintptr" => NumType::Int,
        "float32" | "float64" => NumType::Float,
        "string" => NumType::Str,
        "bool" => NumType::Bool,
        _ => NumType::Unknown,
    }
}

/// The value type written in a `map[K]V`, exactly as written — `*T` keeps its
/// star, which is what tells a nil pointer apart from a zero struct. `None` for
/// anything that is not a map type.
///
/// The key can carry brackets of its own (`map[[2]int]V`) and so can the value
/// (`map[string][]T`), so the key ends at the `]` that closes the one `map[`
/// opened — found by depth, not by the first or last `]`.
fn map_value_ty(ty: &str) -> Option<&str> {
    map_split(ty).map(|(_, v)| v)
}

/// The key type written in a `map[K]V`, exactly as written. `None` for anything
/// that is not a map type.
fn map_key_ty(ty: &str) -> Option<&str> {
    map_split(ty).map(|(k, _)| k)
}

/// Split `map[K]V` into `(K, V)` at the `]` that closes the one `map[` opened.
fn map_split(ty: &str) -> Option<(&str, &str)> {
    let rest = ty.strip_prefix("map[")?;
    let mut depth = 0usize;
    for (i, ch) in rest.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' if depth == 0 => return Some((&rest[..i], &rest[i + 1..])),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The element type named by a container type — `[]T` and `map[K]V` both yield
/// `T`/`V`. `None` for anything that is not a container.
fn elem_of_type(ty: &str) -> Option<String> {
    if let Some(t) = array_elem_ty(ty) {
        return Some(t.to_string());
    }
    if let Some(t) = ty.strip_prefix("[]") {
        return Some(t.to_string());
    }
    map_split(ty).map(|(_, v)| v.to_string())
}

/// The [`host::f32_op`] code for an arithmetic operator, or `None` for the ones
/// Go does not define on floats (`%`, the bitwise set).
fn f32_op_code(op: BinOp) -> Option<i64> {
    Some(match op {
        BinOp::Add => host::f32_op::ADD,
        BinOp::Sub => host::f32_op::SUB,
        BinOp::Mul => host::f32_op::MUL,
        BinOp::Div => host::f32_op::DIV,
        _ => return None,
    })
}

/// A top-level function's signature, for call resolution and return typing.
struct FuncSig {
    arity: usize,
    /// Each parameter's declared Go type, in order. Go converts an untyped
    /// constant argument to the parameter's type at the call — `f(1)` on a
    /// `func f(x float64)` passes a `float64` — and nothing downstream can tell
    /// the two apart once the value has been pushed, so the call site is where
    /// the conversion has to happen.
    param_tys: Vec<String>,
    result: NumType,
    /// The Go type name of the first result (for struct/method type inference).
    result_ty: String,
    /// Every declared result type, in order — what spells the function's type
    /// when it is used as a value.
    results: Vec<String>,
    /// Number of declared result values (for multi-value-return destructuring).
    nresults: usize,
    /// True if the last parameter is variadic (`args ...T`); the trailing call
    /// arguments are packed into a slice.
    variadic: bool,
}

/// A generic function's type parameters and declared parameter types.
struct GenericFn {
    tparams: Vec<String>,
    param_tys: Vec<String>,
    cores: Vec<(String, String)>,
    variadic: bool,
}

/// A collected function literal, compiled to a `$lambda_N` subroutine.
struct LambdaInfo {
    /// The type parameters of the generic function the literal sits in.
    tparams: Vec<String>,
    /// [`Compiler::cur_cores`] of that function.
    cores: Vec<(String, String)>,
    /// The enclosing function's non-escaping variables the literal can name.
    stack_slices: HashSet<String>,
    params: Vec<Param>,
    body: Vec<Stmt>,
    /// True if the last parameter is variadic; the call site packs the trailing
    /// arguments into it exactly as it does for a declared function.
    variadic: bool,
    /// How many results the literal declares, so a call through it destructures
    /// a multi-value return the way a declared function's does.
    nresults: usize,
    /// The declared result types.
    results: Vec<String>,
    /// Result names aligned with `results` (`""` when unnamed). A literal that
    /// names its results binds them as zero-initialized locals, as a declared
    /// function does.
    result_names: Vec<String>,
    /// Free variables captured from the enclosing scope, in capture order.
    captures: Vec<String>,
    /// Aligned with `captures`: whether each was captured by reference (a shared
    /// heap cell) versus by value. Reads/writes of a cell capture go through it.
    cell_captures: Vec<bool>,
    /// Aligned with `captures`: whether each is a scalar the enclosing scope
    /// keeps in a cell because its address is taken.
    addr_captures: Vec<bool>,
    /// Aligned with `captures`: each one's declared Go type as the *enclosing*
    /// scope knew it. A lambda body is compiled with a fresh symbol table, so
    /// without this a captured `chan int` or `float32` would be untyped inside
    /// the closure and lower as if it were an untyped value — which silently
    /// turned `for j := range jobs` on a captured channel into a range over the
    /// channel handle's integer id.
    capture_types: Vec<String>,
    /// Aligned with `captures`: the pointer type of a captured pointer, which
    /// `capture_types` names only by its pointee.
    capture_ptr_types: Vec<Option<String>>,
}

/// A lexical scope inside a subroutine: local/parameter name → frame slot.
struct Scope {
    slots: HashMap<String, u16>,
    next_slot: u16,
}

impl Scope {
    fn new() -> Self {
        Scope {
            slots: HashMap::new(),
            next_slot: 0,
        }
    }

    /// Slot index for `name`, allocating a fresh one on first mention.
    fn slot(&mut self, name: &str) -> u16 {
        if let Some(&s) = self.slots.get(name) {
            return s;
        }
        let s = self.next_slot;
        self.next_slot += 1;
        self.slots.insert(name.to_string(), s);
        s
    }

    /// Whether `name` already has a slot (non-allocating).
    fn has(&self, name: &str) -> bool {
        self.slots.contains_key(name)
    }
}

/// The two temporaries [`Compiler::comma_ok`] leaves a comma-ok form in, plus
/// the value's inferred and written types — what a `:=` needs to declare its
/// name at, and what a `=` reads back to coerce into an existing one.
struct CommaOk {
    value: String,
    ok: String,
    value_num_ty: NumType,
    value_decl_ty: String,
}

/// Back-patch targets for one enclosing breakable construct (`for` loop or
/// `switch`). `break` targets the innermost; `continue` targets the innermost
/// non-switch (loop), so a `continue` inside a switch reaches the enclosing loop.
#[derive(Default)]
struct LoopScope {
    /// The `label:` written immediately before this loop, if any. A labeled
    /// `break`/`continue` names it to leave or step an *outer* loop rather than
    /// the innermost one.
    label: Option<String>,
    breaks: Vec<usize>,
    continues: Vec<usize>,
    is_switch: bool,
}

/// Whether `e` is a call to one of the three `fmt` functions that print and
/// return `(n int, err error)`. Used to decide whether that pair is worth
/// building; see [`Compiler::discard_print`].
fn is_fmt_print_call(e: &Expr) -> bool {
    let Expr::Call { func, .. } = e else {
        return false;
    };
    let Expr::Selector { recv, field } = func.as_ref() else {
        return false;
    };
    matches!(recv.as_ref(), Expr::Ident(p) if p == "fmt")
        && matches!(field.as_str(), "Print" | "Printf" | "Println")
}

struct Compiler {
    b: ChunkBuilder,
    /// Set only while lowering an expression *statement* whose top-level call is
    /// one of `fmt.Print`/`Printf`/`Println`, and consumed by the first such call
    /// that sees it.
    ///
    /// Those three return `(n int, err error)`. Building that pair costs a heap
    /// slice, and the heap is never collected (`heap_alloc` only pushes), so
    /// paying it on every print would retain ~440 bytes per call for a value
    /// nothing reads — measured at 99 MB against 11.5 MB over 200k prints. The
    /// statement form therefore keeps the cheap builtin that answers `Undef`,
    /// and only a print whose result is actually used builds the pair.
    discard_print: bool,
    /// `None` while lowering `main` (global scope); `Some` inside a subroutine.
    scope: Option<Scope>,
    /// Static numeric category of the variables in the current function.
    types: HashMap<String, NumType>,
    /// Static Go type name of each variable in the current function (for struct
    /// value-copy and method dispatch).
    decl_types: HashMap<String, String>,
    /// Every top-level (non-method) function, by name (for call resolution).
    funcs: HashMap<String, FuncSig>,
    /// Package-level variable/constant names (declared at the top level of
    /// `main`, which runs in the global scope). A function references these as
    /// name-indexed globals (`GetVar`/`SetVar`), not local slots.
    globals: HashSet<String>,
    /// Struct type names declared with `type T struct`.
    structs: HashSet<String>,
    /// Each struct type's fields, in declaration order: `(name, type)`.
    struct_fields: HashMap<String, Vec<(String, String)>>,
    /// Each generic struct type's parameter names.
    struct_tparams: HashMap<String, Vec<String>>,
    /// Method arities keyed by `(receiver type, method name)`.
    methods: HashMap<(String, String), usize>,
    /// `(type, method)` for every method declared with a value receiver — the
    /// receiver is copied at the call, so the method's writes stay local.
    value_recv_methods: HashSet<(String, String)>,
    /// Variables declared `var v *T` for a struct `T`. `decl_types` keeps base
    /// types, so it cannot tell `*T` from `T`; `errors.As` needs to, because
    /// the target's type is the dynamic type it looks for in the chain.
    ptr_struct_vars: HashSet<String>,
    /// Set while the panic epilogue is emitted: its return, after the deferred
    /// calls ran, ends a goroutine fatally if the panic is still live.
    unwinding: bool,
    /// Methods whose last parameter is variadic (`func (s *S) Add(xs ...int)`),
    /// whose trailing arguments a call packs into a slice.
    variadic_methods: HashSet<(String, String)>,
    /// Method result counts keyed by `(receiver type, method name)` — lets a
    /// `v, ok := recv.M()` destructure a multi-value method return.
    method_nresults: HashMap<(String, String), usize>,
    /// Each method's declared result type, keyed by `(receiver type, method name)`.
    /// It is the only static-type path to a method call's result, which `%T`
    /// needs when the method returns a defined type.
    method_result_ty: HashMap<(String, String), String>,
    /// Every declared result type of each method, keyed like `methods`: the
    /// signature a method *value* `f.Read` carries, and what `n, err :=
    /// f.Read(p)` types its names from.
    method_results: HashMap<(String, String), Vec<String>>,
    /// Each method's declared parameter types, keyed by `(receiver type,
    /// method name)`. Go converts an untyped constant argument to the
    /// parameter's type at the call, the same as for a plain function.
    method_param_tys: HashMap<(String, String), Vec<String>>,
    /// Each interface type's method set, keyed by its name — both declared
    /// (`type Stringer interface{…}`) and anonymous (`interface{ Unwrap() error }`,
    /// registered by the parser under a canonical name). Only method-bearing
    /// interfaces are here; the empty interface matches everything and needs no
    /// test. A type assertion or type-switch case naming one of these lowers to a
    /// method-set check instead of a type-tag comparison.
    iface_methods: HashMap<String, Vec<String>>,
    /// Every declared interface type's name, including the method-less ones that
    /// `iface_methods` omits. Naming one in call position — `error(e)`, `any(3)`,
    /// `Stringer(v)` — is Go's identity conversion to an interface type.
    iface_names: HashSet<String>,
    /// `type Name <base>` over a non-struct, non-interface base, as name → base.
    /// Naming one in call position is a conversion, and the name is what `%T`
    /// prints — `main.Weekday`, not `int`.
    defined_types: HashMap<String, String>,
    /// The stack of enclosing `for` loops (innermost last).
    loops: Vec<LoopScope>,
    /// `return`/jump-outs emitted inside `main`, patched to the end of `main`.
    main_exits: Vec<usize>,
    /// Monotonic counter for compiler-generated temporaries (`for … range`).
    temp_counter: u32,
    /// Function literals collected during lowering; each is compiled to a hidden
    /// `$lambda_N` subroutine after the named functions.
    lambdas: Vec<LambdaInfo>,
    /// Variables statically known to hold a specific closure (name → lambda id),
    /// so `f(args)` on such a variable dispatches directly.
    closure_vars: HashMap<String, i64>,
    /// The current function's receiver and parameters typed `*T` for a defined
    /// non-struct `T`. Such a pointer is a heap cell holding the value (see
    /// [`host::GDEREF`]), so `*p` reads through the cell.
    cell_ptrs: HashSet<String>,
    /// `(struct type, name)` pairs whose selector is ambiguous — two fields or
    /// methods at the shallowest depth ([`crate::ast::Selected::Ambiguous`]).
    /// Selecting one is a compile error, as in Go.
    ambiguous_selectors: HashSet<(String, String)>,
    /// The package-level untyped integer constants, by name, with their exact
    /// values — what [`Self::untyped_int_const`] folds a name to.
    const_ints: HashMap<String, i128>,
    /// `&x` arguments, with `x` a slice or map, of the user calls being
    /// emitted: the variable and the temporary holding its pointer. Once the
    /// call returns `x` is reloaded through the pointer ([`Self::emit_arg`]).
    addr_writebacks: Vec<(Expr, String)>,
    /// Locals of the current function declared as `p := &x` with `x` a slice
    /// or map — the variable each one addresses. A `*p = v` and a call handed
    /// `p` reload `x` through it afterwards, as a call handed `&x` does.
    ptr_aliases: HashMap<String, Expr>,
    /// How many [`Self::call`]s are being emitted — the ones that drain
    /// `addr_writebacks`. A `go` / `defer` call records nothing.
    call_depth: usize,
    /// While compiling a lambda body: its captured variables (name → index into
    /// the closure's captures). `emit_get` reads these from the closure (slot 0).
    active_captures: HashMap<String, u16>,
    /// When true, emit a per-statement `CallBuiltin(DBG_LINE)` marker so `--dap`
    /// can stop on statement lines. Normal runs leave this off (zero extra ops).
    debug: bool,
    /// True when the program contains an inline `rust {}` block (a
    /// `__rust_compile(...)` call), so a bare-name call may be an FFI export.
    has_ffi: bool,
    /// Whether a `select` was compiled ([`Compiler::emit_select_chan`]).
    selects: bool,
    /// True while compiling a function/lambda/`main` whose body has `defer`
    /// statements — gates the defer-frame prologue and the return-time drain.
    fn_has_defer: bool,
    /// True when the program calls `panic`/`recover` anywhere — gates the panic
    /// unwind machinery (post-call checks + a per-function panic epilogue) so
    /// programs that never panic pay nothing.
    uses_panic: bool,
    /// Forward jumps (from `panic` sites and post-call unwind checks) to the
    /// current function's panic epilogue; patched when that epilogue is emitted.
    panic_jumps: Vec<usize>,
    /// The current function body's `label:` positions, and the `goto` jumps
    /// waiting for them — resolved by [`Self::resolve_gotos`] once the whole
    /// body is emitted, since a `goto` may jump forward.
    labels: HashMap<String, (usize, u32)>,
    gotos: Vec<(String, usize, u32)>,
    /// Labels a labeled `break`/`continue` named in the current body — with
    /// the `goto` targets, the labels that are used. Go rejects any other.
    branch_labels: HashSet<String>,
    /// This function's params/locals that are captured by a nested closure and
    /// so live in a shared heap cell (Go's capture-by-reference). Reads/writes go
    /// through the cell; a captured cell handle is shared with the closure.
    boxed: HashSet<String>,
    /// Globals some closure in the program captures. Each lives in a cell from
    /// its declaration, so a closure that writes one and every function that
    /// reads it see the same variable.
    global_cells: HashSet<String>,
    /// The generic functions of the program, by name: their type parameters
    /// and declared parameter types, which a call site unifies with its
    /// arguments' static types to resolve the type arguments.
    generic_fns: HashMap<String, GenericFn>,
    /// The type parameters in scope in the function being compiled. Each is
    /// bound at run time in a local named `$T_<name>` ([`host::GTARG`]).
    cur_tparams: Vec<String>,
    /// Those of them whose constraint has one composite core type, with it
    /// ([`crate::ast::Inference::cores`]).
    cur_cores: Vec<(String, String)>,
    /// Explicit type arguments of the instantiated callee being lowered
    /// (`F[int](x)`), consumed by the call that follows.
    explicit_targs: Option<Vec<String>>,
    /// The program's escape analysis ([`crate::escape`]).
    escape: crate::escape::Escape,
    /// The current function's variables that never leave its frame: an `append`
    /// to one starts from a stack buffer.
    stack_slices: HashSet<String>,
    /// Locals and parameters declared with a pointer type, by name, with the
    /// type as written. `decl_types` keeps only the pointee, so this is what
    /// lets a nil pointer operand of `fmt` name its type.
    ptr_types: HashMap<String, String>,
    /// This function's scalar locals whose address is taken (`&n`). Each is
    /// boxed in a cell, and the cell *is* the pointer `&n` evaluates to.
    addr_cells: HashSet<String>,
    /// The members of `addr_cells` whose declaration does not show their type
    /// (`x := w.v`, a range variable): `&x` is the cell only once the declared
    /// type turns out to be one a cell addresses ([`Self::is_addr_cell`]).
    addr_untyped: HashSet<String>,
    /// Package-level scalars whose address is taken anywhere in the program.
    global_addr_cells: HashSet<String>,
    /// Set while the `yield` closure of a range-over-func loop is emitted: it
    /// runs synchronously in the loop's own VM, so it reads and writes
    /// globals directly instead of capturing them.
    yield_reads_globals: bool,
    /// While compiling a lambda: which of its captures are cells (captured by
    /// reference). A cell capture is dereferenced on read and written through.
    active_cell_captures: HashSet<String>,
    /// The current function's named result variables (empty when results are
    /// unnamed). They are zero-initialized locals; `return e…` assigns them, a
    /// bare `return`/fall-off/recovered-panic returns their current values, and a
    /// deferred closure may mutate them (they are boxed when captured).
    named_results: Vec<String>,
    /// The current function's declared result types, so `return nil` for a
    /// slice/map result emits that type's typed nil rather than a bare `Undef`.
    fn_results: Vec<String>,
    /// The static type of each package-level variable, as its declaration at the
    /// top of `main` recorded it: `(types, decl_types, ptr_types)` entries.
    /// A function body starts from a cleared symbol table, and Go's package
    /// block encloses it, so each body is seeded with these — a `map[K]T` global
    /// misses with `T`'s zero, a `uint8` global wraps, a struct global copies.
    /// The first declaration of a name wins: a `main` local that shadows a
    /// global comes later in `main`'s body, and no function can see it.
    global_tys: HashMap<String, (NumType, String, Option<String>)>,
}

/// Whether the program (a function body, recursing everywhere including nested
/// literals) calls `panic` or `recover`, or defers a call — the gate for the
/// unwind machinery.
fn body_uses_panic(body: &[Stmt]) -> bool {
    fn ex(e: &Expr) -> bool {
        match e {
            Expr::Call { func, args, .. } => {
                matches!(func.as_ref(), Expr::Ident(n) if n == "panic" || n == "recover")
                    || ex(func)
                    || args.iter().any(ex)
            }
            Expr::Unary { rhs, .. } => ex(rhs),
            Expr::Binary { lhs, rhs, .. } => ex(lhs) || ex(rhs),
            Expr::Selector { recv, .. } => ex(recv),
            Expr::TypeAssert { expr, .. } => ex(expr),
            Expr::Index { recv, index } => ex(recv) || ex(index),
            Expr::FuncLit { body, .. } => body_uses_panic(body),
            Expr::SliceLit { elems, .. } => elems.iter().any(ex),
            Expr::MapLit { pairs, .. } => pairs.iter().any(|(k, v)| ex(k) || ex(v)),
            Expr::StructLit { fields, .. } => fields.iter().any(|(_, v)| ex(v)),
            Expr::Recv { chan } => ex(chan),
            _ => false,
        }
    }
    fn st(s: &Stmt) -> bool {
        match s {
            Stmt::Var { init, .. } => init.as_ref().is_some_and(ex),
            Stmt::Short { values, .. } => values.iter().any(ex),
            Stmt::Assign { target, value, .. } => ex(target) || ex(value),
            Stmt::AssignMulti {
                targets, values, ..
            } => targets.iter().any(ex) || values.iter().any(ex),
            Stmt::IncDec { target, .. } => ex(target),
            Stmt::ExprStmt(e) => ex(e),
            Stmt::Return(vs, _) => vs.iter().any(ex),
            Stmt::If {
                init,
                then,
                els,
                cond,
                ..
            } => {
                init.as_deref().is_some_and(st)
                    || ex(cond)
                    || body_uses_panic(then)
                    || body_uses_panic(els)
            }
            Stmt::For {
                init, cond, body, ..
            } => {
                init.as_deref().is_some_and(st)
                    || cond.as_ref().is_some_and(ex)
                    || body_uses_panic(body)
            }
            Stmt::ForRange { body, .. } => body_uses_panic(body),
            Stmt::Block(b) => body_uses_panic(b),
            Stmt::Go { call, .. } => ex(call),
            // A deferred call runs while a fault unwinds, before Go prints it:
            // a program with a `defer` needs the unwind machinery to honor that.
            Stmt::Defer { .. } => true,
            Stmt::Send { chan, val, .. } => ex(chan) || ex(val),
            Stmt::Select { cases, default, .. } => {
                cases.iter().any(|c| body_uses_panic(&c.body))
                    || default.as_deref().is_some_and(body_uses_panic)
            }
            Stmt::Switch {
                init,
                tag,
                cases,
                default,
                ..
            } => {
                init.as_deref().is_some_and(st)
                    || tag.as_ref().is_some_and(ex)
                    || cases
                        .iter()
                        .any(|c| c.exprs.iter().any(ex) || body_uses_panic(&c.body))
                    || default.as_deref().is_some_and(body_uses_panic)
            }
            Stmt::TypeSwitch {
                init,
                expr,
                cases,
                default,
                ..
            } => {
                init.as_deref().is_some_and(st)
                    || ex(expr)
                    || cases.iter().any(|c| body_uses_panic(&c.body))
                    || default.as_deref().is_some_and(body_uses_panic)
            }
            Stmt::Break(..)
            | Stmt::Continue(..)
            | Stmt::Fallthrough(_)
            | Stmt::Goto(..)
            | Stmt::Label(..) => false,
        }
    }
    body.iter().any(st)
}

/// The set of a function's parameters/locals that are captured by some nested
/// closure and must therefore be *boxed* (stored in a shared heap cell) so a
/// closure's writes propagate — Go's capture-by-reference. Computed structurally
/// before the body is compiled: the intersection of (names free in a nested
/// function literal) and (this function's own params/locals).
fn boxed_vars(params: &[Param], body: &[Stmt]) -> HashSet<String> {
    let mut captured = HashSet::new();
    for s in body {
        collect_captured(s, &mut captured);
    }
    if captured.is_empty() {
        return HashSet::new();
    }
    let mut locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
    for s in body {
        collect_locals(s, &mut locals);
    }
    // Loop variables are excluded: Go 1.22 gives them per-iteration value
    // semantics, which capture-by-value already models correctly. Boxing them
    // into one shared cell would regress to pre-1.22 (all closures see the last
    // value).
    let mut loop_vars = HashSet::new();
    for s in body {
        collect_loop_vars(s, &mut loop_vars);
    }
    // A loop variable a closure *writes* needs a cell of its own per iteration
    // (re-made before each post statement); one that is only read is captured
    // by value, which already gives each iteration its own.
    let written = closure_assigned_names(body);
    captured
        .intersection(&locals)
        .filter(|n| !loop_vars.contains(*n) || written.contains(*n))
        .cloned()
        .collect()
}

/// The names assigned (`=`, `op=`, `++`) inside function literals anywhere in
/// `body`.
fn closure_assigned_names(body: &[Stmt]) -> HashSet<String> {
    fn ex(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::FuncLit { body, .. } => {
                let mut v = Vec::new();
                assigned_idents(body, &mut v);
                out.extend(v);
                for s in body {
                    walk_stmt_exprs(s, &mut |e| ex(e, out));
                }
            }
            Expr::Unary { rhs, .. } => ex(rhs, out),
            Expr::Binary { lhs, rhs, .. } => {
                ex(lhs, out);
                ex(rhs, out);
            }
            Expr::Call { func, args, .. } => {
                ex(func, out);
                args.iter().for_each(|a| ex(a, out));
            }
            Expr::Selector { recv, .. } => ex(recv, out),
            Expr::Index { recv, index } => {
                ex(recv, out);
                ex(index, out);
            }
            Expr::SliceLit { elems, .. } => elems.iter().for_each(|x| ex(x, out)),
            Expr::StructLit { fields, .. } => fields.iter().for_each(|(_, v)| ex(v, out)),
            Expr::TypeAssert { expr, .. } => ex(expr, out),
            _ => {}
        }
    }
    let mut out = HashSet::new();
    for s in body {
        walk_stmt_exprs(s, &mut |e| ex(e, &mut out));
    }
    out
}

/// Bind the type parameters in `pattern` (a declared parameter type such as
/// `[]T` or `map[K]V`) against the static type `actual` of an argument.
fn unify_type(pattern: &str, actual: &str, tparams: &[String], bound: &mut [Option<String>]) {
    if let Some(i) = tparams.iter().position(|t| t == pattern) {
        if bound[i].is_none() {
            bound[i] = Some(actual.to_string());
        }
        return;
    }
    if let (Some(p), Some(a)) = (pattern.strip_prefix("[]"), actual.strip_prefix("[]")) {
        return unify_type(p, a, tparams, bound);
    }
    if let (Some(p), Some(a)) = (pattern.strip_prefix('*'), actual.strip_prefix('*')) {
        return unify_type(p, a, tparams, bound);
    }
    if let (Some(p), Some(a)) = (pattern.strip_prefix("chan "), actual.strip_prefix("chan ")) {
        return unify_type(p, a, tparams, bound);
    }
    if let (Some((pk, pv)), Some((ak, av))) = (map_split(pattern), map_split(actual)) {
        unify_type(pk, ak, tparams, bound);
        unify_type(pv, av, tparams, bound);
        return;
    }
    if let (Some(p), Some(a)) = (func_sig(pattern), func_sig(actual)) {
        let types = |s: &crate::ast::FuncSig| [s.params.clone(), s.results.clone()].concat();
        for (p, a) in types(&p).iter().zip(&types(&a)) {
            unify_type(p, a, tparams, bound);
        }
        return;
    }
    // `Stack[T]` against an instance of `Stack`.
    let instance = pattern.split_once('[').zip(host::instance_parts(actual));
    if let Some(((base, params), (actual_base, targs))) = instance {
        let params = split_type_list(params.strip_suffix(']').unwrap_or(params));
        if base == actual_base && params.len() == targs.len() {
            for (p, a) in params.iter().zip(targs.iter()) {
                unify_type(p, a, tparams, bound);
            }
        }
    }
}

/// Every identifier whose address `&name` is taken somewhere in `body`,
/// descending into nested function literals.
fn addr_taken_names(body: &[Stmt]) -> HashSet<String> {
    fn ex(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::Unary { op, rhs } => {
                if let (UnOp::Addr, Expr::Ident(n)) = (op, &**rhs) {
                    out.insert(n.clone());
                }
                ex(rhs, out);
            }
            Expr::Binary { lhs, rhs, .. } => {
                ex(lhs, out);
                ex(rhs, out);
            }
            Expr::Call { func, args, .. } => {
                ex(func, out);
                args.iter().for_each(|a| ex(a, out));
            }
            Expr::Selector { recv, .. } => ex(recv, out),
            Expr::Index { recv, index } => {
                ex(recv, out);
                ex(index, out);
            }
            Expr::Slice {
                recv,
                low,
                high,
                max,
            } => {
                ex(recv, out);
                for b in [low, high, max].into_iter().flatten() {
                    ex(b, out);
                }
            }
            Expr::SliceLit { elems, .. } => elems.iter().for_each(|e| ex(e, out)),
            Expr::MapLit { pairs, .. } => pairs.iter().for_each(|(k, v)| {
                ex(k, out);
                ex(v, out);
            }),
            Expr::StructLit { fields, .. } => fields.iter().for_each(|(_, v)| ex(v, out)),
            Expr::Make {
                len,
                cap,
                elem_zero,
                ..
            } => {
                for b in [len, cap].into_iter().flatten() {
                    ex(b, out);
                }
                ex(elem_zero, out);
            }
            Expr::MakeChan { cap: Some(c), .. } => ex(c, out),
            Expr::Recv { chan } => ex(chan, out),
            Expr::TypeAssert { expr, .. } => ex(expr, out),
            Expr::FuncLit { body, .. } => {
                for s in body {
                    walk_stmt_exprs(s, &mut |e| ex(e, out));
                }
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    for s in body {
        walk_stmt_exprs(s, &mut |e| ex(e, &mut out));
    }
    out
}

/// Add to `out` the locals `s` declares by `:=` or `range` from an expression
/// that is not itself a composite literal or `make`.
fn collect_untyped_locals(s: &Stmt, out: &mut HashSet<String>) {
    let mut all = |b: &[Stmt]| b.iter().for_each(|s| collect_untyped_locals(s, out));
    match s {
        Stmt::Short { names, values, .. } => {
            let composite = |e: &Expr| {
                matches!(
                    e,
                    Expr::StructLit { .. }
                        | Expr::SliceLit { .. }
                        | Expr::MapLit { .. }
                        | Expr::Make { .. }
                )
            };
            let paired = names.len() == values.len();
            for (i, n) in names.iter().enumerate() {
                if !paired || !composite(&values[i]) {
                    out.insert(n.clone());
                }
            }
        }
        Stmt::ForRange {
            key,
            val,
            define,
            body,
            ..
        } => {
            all(body);
            if *define {
                out.extend(key.iter().chain(val).cloned());
            }
        }
        Stmt::If {
            init, then, els, ..
        } => {
            all(then);
            all(els);
            if let Some(i) = init {
                collect_untyped_locals(i, out);
            }
        }
        Stmt::For { init, body, .. } => {
            all(body);
            if let Some(i) = init {
                collect_untyped_locals(i, out);
            }
        }
        Stmt::Block(b) => all(b),
        Stmt::Switch {
            init,
            cases,
            default,
            ..
        } => {
            cases.iter().for_each(|c| all(&c.body));
            default.iter().for_each(|d| all(d));
            if let Some(i) = init {
                collect_untyped_locals(i, out);
            }
        }
        Stmt::TypeSwitch { cases, default, .. } => {
            cases.iter().for_each(|c| all(&c.body));
            default.iter().for_each(|d| all(d));
        }
        Stmt::Select { cases, default, .. } => {
            cases.iter().for_each(|c| all(&c.body));
            default.iter().for_each(|d| all(d));
        }
        _ => {}
    }
}

/// Names introduced as loop variables (a `for … := …` init or `for … range`),
/// excluded from boxing (they keep Go 1.22 per-iteration value semantics).
fn collect_loop_vars(s: &Stmt, out: &mut HashSet<String>) {
    match s {
        Stmt::For { init, body, .. } => {
            if let Some(i) = init {
                collect_locals(i, out);
            }
            body.iter().for_each(|s| collect_loop_vars(s, out));
        }
        Stmt::ForRange { key, val, body, .. } => {
            out.extend(key.iter().cloned());
            out.extend(val.iter().cloned());
            body.iter().for_each(|s| collect_loop_vars(s, out));
        }
        Stmt::If { then, els, .. } => {
            then.iter().for_each(|s| collect_loop_vars(s, out));
            els.iter().for_each(|s| collect_loop_vars(s, out));
        }
        Stmt::Block(b) => b.iter().for_each(|s| collect_loop_vars(s, out)),
        Stmt::Select { cases, default, .. } => {
            for c in cases {
                c.body.iter().for_each(|s| collect_loop_vars(s, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| collect_loop_vars(s, out));
            }
        }
        Stmt::Switch { cases, default, .. } => {
            for c in cases {
                c.body.iter().for_each(|s| collect_loop_vars(s, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| collect_loop_vars(s, out));
            }
        }
        _ => {}
    }
}

/// Add to `out` the free names of every function literal reachable in `s` (a
/// nested closure's free names bubble up through its enclosing literal).
fn collect_captured(s: &Stmt, out: &mut HashSet<String>) {
    fn ex(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::FuncLit {
                params,
                result_names,
                body,
                ..
            } => {
                let mut bound: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
                bound.extend(result_names.iter().cloned());
                for s in body {
                    free_stmt(s, &mut bound, out);
                }
            }
            Expr::Unary { rhs, .. } => ex(rhs, out),
            Expr::Binary { lhs, rhs, .. } => {
                ex(lhs, out);
                ex(rhs, out);
            }
            Expr::Call { func, args, .. } => {
                ex(func, out);
                args.iter().for_each(|a| ex(a, out));
            }
            Expr::Selector { recv, .. } => ex(recv, out),
            Expr::TypeAssert { expr, .. } => ex(expr, out),
            Expr::Index { recv, index } => {
                ex(recv, out);
                ex(index, out);
            }
            Expr::SliceLit { elems, .. } => elems.iter().for_each(|e| ex(e, out)),
            Expr::MapLit { pairs, .. } => pairs.iter().for_each(|(k, v)| {
                ex(k, out);
                ex(v, out);
            }),
            Expr::StructLit { fields, .. } => fields.iter().for_each(|(_, v)| ex(v, out)),
            Expr::Make {
                len,
                cap,
                elem_zero,
                ..
            } => {
                for b in [len, cap].into_iter().flatten() {
                    ex(b, out);
                }
                ex(elem_zero, out);
            }
            Expr::MakeChan { cap: Some(c), .. } => ex(c, out),
            Expr::MakeChan { cap: None, .. } => {}
            Expr::Recv { chan } => ex(chan, out),
            _ => {}
        }
    }
    walk_stmt_exprs(s, &mut |e| ex(e, out));
}

/// Add to `out` the names of variables declared at this function level (params
/// handled by the caller); does not descend into nested function literals.
fn collect_locals(s: &Stmt, out: &mut HashSet<String>) {
    match s {
        Stmt::Var { name, .. } => {
            out.insert(name.clone());
        }
        Stmt::Short { names, .. } => out.extend(names.iter().cloned()),
        Stmt::ForRange { key, val, body, .. } => {
            out.extend(key.iter().cloned());
            out.extend(val.iter().cloned());
            body.iter().for_each(|s| collect_locals(s, out));
        }
        Stmt::If {
            init, then, els, ..
        } => {
            if let Some(i) = init {
                collect_locals(i, out);
            }
            then.iter().for_each(|s| collect_locals(s, out));
            els.iter().for_each(|s| collect_locals(s, out));
        }
        Stmt::For {
            init, post, body, ..
        } => {
            if let Some(i) = init {
                collect_locals(i, out);
            }
            if let Some(p) = post {
                collect_locals(p, out);
            }
            body.iter().for_each(|s| collect_locals(s, out));
        }
        Stmt::Block(b) => b.iter().for_each(|s| collect_locals(s, out)),
        Stmt::Select { cases, default, .. } => {
            for c in cases {
                if let SelectComm::Recv { bind, ok_bind, .. } = &c.comm {
                    for b in [bind, ok_bind].into_iter().flatten() {
                        out.insert(b.clone());
                    }
                }
                c.body.iter().for_each(|s| collect_locals(s, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| collect_locals(s, out));
            }
        }
        Stmt::Switch {
            init,
            cases,
            default,
            ..
        } => {
            if let Some(i) = init {
                collect_locals(i, out);
            }
            for c in cases {
                c.body.iter().for_each(|s| collect_locals(s, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| collect_locals(s, out));
            }
        }
        _ => {}
    }
}

/// Free-name walk of a statement: a referenced identifier not in `bound` is free
/// (added to `out`). `bound` grows monotonically (matching [`Compiler::fv_stmt`]).
pub(crate) fn free_stmt(s: &Stmt, bound: &mut HashSet<String>, out: &mut HashSet<String>) {
    let fe = free_expr;
    match s {
        Stmt::Var { name, init, .. } => {
            if let Some(e) = init {
                fe(e, bound, out);
            }
            bound.insert(name.clone());
        }
        Stmt::Short { names, values, .. } => {
            values.iter().for_each(|v| fe(v, bound, out));
            bound.extend(names.iter().cloned());
        }
        Stmt::Assign { target, value, .. } => {
            fe(target, bound, out);
            fe(value, bound, out);
        }
        Stmt::AssignMulti {
            targets, values, ..
        } => {
            targets.iter().for_each(|e| fe(e, bound, out));
            values.iter().for_each(|e| fe(e, bound, out));
        }
        Stmt::IncDec { target, .. } => fe(target, bound, out),
        Stmt::ExprStmt(e) => fe(e, bound, out),
        Stmt::Return(vs, _) => vs.iter().for_each(|e| fe(e, bound, out)),
        Stmt::If {
            init,
            cond,
            then,
            els,
            ..
        } => {
            if let Some(i) = init {
                free_stmt(i, bound, out);
            }
            fe(cond, bound, out);
            then.iter().for_each(|s| free_stmt(s, bound, out));
            els.iter().for_each(|s| free_stmt(s, bound, out));
        }
        Stmt::For {
            init,
            cond,
            post,
            body,
            ..
        } => {
            if let Some(i) = init {
                free_stmt(i, bound, out);
            }
            if let Some(c) = cond {
                fe(c, bound, out);
            }
            if let Some(p) = post {
                free_stmt(p, bound, out);
            }
            body.iter().for_each(|s| free_stmt(s, bound, out));
        }
        Stmt::ForRange {
            key,
            val,
            iter,
            body,
            ..
        } => {
            fe(iter, bound, out);
            bound.extend(key.iter().cloned());
            bound.extend(val.iter().cloned());
            body.iter().for_each(|s| free_stmt(s, bound, out));
        }
        Stmt::Go { call, .. } | Stmt::Defer { call, .. } => fe(call, bound, out),
        Stmt::Send { chan, val, .. } => {
            fe(chan, bound, out);
            fe(val, bound, out);
        }
        Stmt::Select { cases, default, .. } => {
            for c in cases {
                match &c.comm {
                    SelectComm::Recv {
                        bind,
                        ok_bind,
                        chan,
                        ..
                    } => {
                        fe(chan, bound, out);
                        for b in [bind, ok_bind].into_iter().flatten() {
                            bound.insert(b.clone());
                        }
                    }
                    SelectComm::Send { chan, val } => {
                        fe(chan, bound, out);
                        fe(val, bound, out);
                    }
                }
                c.body.iter().for_each(|s| free_stmt(s, bound, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| free_stmt(s, bound, out));
            }
        }
        Stmt::Switch {
            init,
            tag,
            cases,
            default,
            ..
        } => {
            if let Some(i) = init {
                free_stmt(i, bound, out);
            }
            if let Some(t) = tag {
                fe(t, bound, out);
            }
            for c in cases {
                c.exprs.iter().for_each(|e| fe(e, bound, out));
                c.body.iter().for_each(|s| free_stmt(s, bound, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| free_stmt(s, bound, out));
            }
        }
        Stmt::TypeSwitch {
            init,
            bind,
            expr,
            cases,
            default,
            ..
        } => {
            if let Some(i) = init {
                free_stmt(i, bound, out);
            }
            fe(expr, bound, out);
            if let Some(b) = bind {
                bound.insert(b.clone());
            }
            for c in cases {
                c.body.iter().for_each(|s| free_stmt(s, bound, out));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| free_stmt(s, bound, out));
            }
        }
        Stmt::Block(b) => b.iter().for_each(|s| free_stmt(s, bound, out)),
        Stmt::Break(..)
        | Stmt::Continue(..)
        | Stmt::Fallthrough(_)
        | Stmt::Goto(..)
        | Stmt::Label(..) => {}
    }
}

/// Free-name walk of an expression (see [`free_stmt`]).
fn free_expr(e: &Expr, bound: &HashSet<String>, out: &mut HashSet<String>) {
    match e {
        Expr::Ident(n) => {
            if !bound.contains(n) {
                out.insert(n.clone());
            }
        }
        Expr::Unary { rhs, .. } => free_expr(rhs, bound, out),
        Expr::Binary { lhs, rhs, .. } => {
            free_expr(lhs, bound, out);
            free_expr(rhs, bound, out);
        }
        Expr::Call { func, args, .. } => {
            free_expr(func, bound, out);
            args.iter().for_each(|a| free_expr(a, bound, out));
        }
        Expr::Selector { recv, .. } => free_expr(recv, bound, out),
        Expr::TypeAssert { expr, .. } => free_expr(expr, bound, out),
        Expr::Index { recv, index } => {
            free_expr(recv, bound, out);
            free_expr(index, bound, out);
        }
        Expr::SliceLit { elems, .. } => elems.iter().for_each(|e| free_expr(e, bound, out)),
        Expr::MapLit { pairs, .. } => pairs.iter().for_each(|(k, v)| {
            free_expr(k, bound, out);
            free_expr(v, bound, out);
        }),
        Expr::StructLit { fields, .. } => fields.iter().for_each(|(_, v)| free_expr(v, bound, out)),
        Expr::Make {
            len,
            cap,
            elem_zero,
            ..
        } => {
            for b in [len, cap].into_iter().flatten() {
                free_expr(b, bound, out);
            }
            free_expr(elem_zero, bound, out);
        }
        Expr::MakeChan { cap: Some(c), .. } => free_expr(c, bound, out),
        Expr::MakeChan { cap: None, .. } => {}
        Expr::Recv { chan } => free_expr(chan, bound, out),
        // A nested function literal: its free names (minus its own params) are
        // free in the enclosing one too.
        Expr::FuncLit {
            params,
            result_names,
            body,
            ..
        } => {
            let mut inner = bound.clone();
            inner.extend(params.iter().map(|p| p.name.clone()));
            inner.extend(result_names.iter().cloned());
            for s in body {
                free_stmt(s, &mut inner, out);
            }
        }
        _ => {}
    }
}

/// Apply `f` to every expression directly in a statement (not descending into
/// nested statements' own expressions beyond the immediate ones); used to reach
/// function literals for capture analysis.
pub(crate) fn walk_stmt_exprs(s: &Stmt, f: &mut impl FnMut(&Expr)) {
    match s {
        Stmt::Var { init: Some(e), .. } => f(e),
        Stmt::Var { init: None, .. } => {}
        Stmt::Short { values, .. } => values.iter().for_each(&mut *f),
        Stmt::Assign { target, value, .. } => {
            f(target);
            f(value);
        }
        Stmt::AssignMulti {
            targets, values, ..
        } => {
            targets.iter().for_each(&mut *f);
            values.iter().for_each(&mut *f);
        }
        Stmt::IncDec { target, .. } => f(target),
        Stmt::ExprStmt(e) => f(e),
        Stmt::Return(vs, _) => vs.iter().for_each(&mut *f),
        Stmt::If {
            init,
            cond,
            then,
            els,
            ..
        } => {
            if let Some(i) = init {
                walk_stmt_exprs(i, f);
            }
            f(cond);
            then.iter().for_each(|s| walk_stmt_exprs(s, f));
            els.iter().for_each(|s| walk_stmt_exprs(s, f));
        }
        Stmt::For {
            init,
            cond,
            post,
            body,
            ..
        } => {
            if let Some(i) = init {
                walk_stmt_exprs(i, f);
            }
            if let Some(c) = cond {
                f(c);
            }
            if let Some(p) = post {
                walk_stmt_exprs(p, f);
            }
            body.iter().for_each(|s| walk_stmt_exprs(s, f));
        }
        Stmt::ForRange { iter, body, .. } => {
            f(iter);
            body.iter().for_each(|s| walk_stmt_exprs(s, f));
        }
        Stmt::Go { call, .. } | Stmt::Defer { call, .. } => f(call),
        Stmt::Send { chan, val, .. } => {
            f(chan);
            f(val);
        }
        Stmt::Select { cases, default, .. } => {
            for c in cases {
                match &c.comm {
                    SelectComm::Recv { chan, .. } => f(chan),
                    SelectComm::Send { chan, val } => {
                        f(chan);
                        f(val);
                    }
                }
                c.body.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
        }
        Stmt::Switch {
            init,
            tag,
            cases,
            default,
            ..
        } => {
            if let Some(i) = init {
                walk_stmt_exprs(i, f);
            }
            if let Some(t) = tag {
                f(t);
            }
            for c in cases {
                c.exprs.iter().for_each(&mut *f);
                c.body.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
        }
        Stmt::TypeSwitch {
            init,
            expr,
            cases,
            default,
            ..
        } => {
            if let Some(i) = init {
                walk_stmt_exprs(i, f);
            }
            f(expr);
            for c in cases {
                c.body.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
            if let Some(d) = default {
                d.iter().for_each(|s| walk_stmt_exprs(s, f));
            }
        }
        Stmt::Block(b) => b.iter().for_each(|s| walk_stmt_exprs(s, f)),
        Stmt::Break(..)
        | Stmt::Continue(..)
        | Stmt::Fallthrough(_)
        | Stmt::Goto(..)
        | Stmt::Label(..) => {}
    }
}

/// Whether `body` contains a `defer` at this function level (not descending into
/// nested function literals, whose defers belong to their own invocation).
fn body_has_defer(body: &[Stmt]) -> bool {
    body.iter().any(stmt_has_defer)
}

fn stmt_has_defer(s: &Stmt) -> bool {
    match s {
        Stmt::Defer { .. } => true,
        Stmt::If { then, els, .. } => body_has_defer(then) || body_has_defer(els),
        Stmt::For { body, .. } | Stmt::ForRange { body, .. } => body_has_defer(body),
        Stmt::Block(b) => body_has_defer(b),
        Stmt::Select { cases, default, .. } => {
            cases.iter().any(|c| body_has_defer(&c.body))
                || default.as_deref().is_some_and(body_has_defer)
        }
        Stmt::Switch { cases, default, .. } => {
            cases.iter().any(|c| body_has_defer(&c.body))
                || default.as_deref().is_some_and(body_has_defer)
        }
        _ => false,
    }
}

/// Lower a whole program to a runnable chunk.
pub fn compile(prog: &Program) -> Result<Chunk, String> {
    compile_with(prog, false)
}

/// Compile with per-statement `DBG_LINE` line markers for the `--dap` debugger.
/// Identical to [`compile`] except each statement is preceded by a marker
/// carrying its source line (see [`crate::host::DBG_LINE`]).
pub fn compile_debug(prog: &Program) -> Result<Chunk, String> {
    compile_with(prog, true)
}

/// Collect the package-level variable/constant names — those declared at the
/// top level of `main` (a `var`/`const`/`:=`, including grouped `const (…)` /
/// `var (…)` blocks, which lower to a `Block` of `Var`s). These are stored as
/// name-indexed globals, so functions reference them via `GetVar`/`SetVar`.
fn collect_globals(stmts: &[Stmt]) -> HashSet<String> {
    fn add(s: &Stmt, g: &mut HashSet<String>) {
        match s {
            Stmt::Var { name, .. } => {
                g.insert(name.clone());
            }
            Stmt::Short { names, .. } => {
                g.extend(names.iter().cloned());
            }
            // Grouped `const (…)` / `var (…)` blocks lower to a `Block` of `Var`s.
            Stmt::Block(b) => {
                for s in b {
                    add(s, g);
                }
            }
            _ => {}
        }
    }
    let mut g = HashSet::new();
    for s in stmts {
        add(s, &mut g);
    }
    g
}

/// Synthesize the forwarding methods Go's field/method promotion implies: for
/// every struct that embeds another, each method of the embedded type that the
/// outer type does not declare itself becomes a real method on the outer type
/// whose body forwards to the embedded value. Making them real methods (rather
/// than a lookup rule) means static dispatch, dynamic dispatch, and interface
/// satisfaction all see the promoted method with no further special-casing.
fn promoted_methods(prog: &Program) -> Vec<Func> {
    let field_types: HashMap<&str, Vec<&Param>> = prog
        .types
        .iter()
        .map(|t| (t.name.as_str(), t.fields.iter().collect()))
        .collect();
    // The embedded fields of `ty`: each field's name and the type it holds.
    // The name is the type's own, unqualified — `PathError` for an embedded
    // `fs.PathError`, which the linker has qualified to `io/fs.PathError`.
    let embedded = |ty: &str| -> Vec<(String, String)> {
        prog.types
            .iter()
            .find(|t| t.name == ty)
            .map(|t| {
                t.fields
                    .iter()
                    .filter(|f| t.is_embedded(&f.name))
                    .map(|f| (f.name.clone(), base_type(&f.ty)))
                    .collect()
            })
            .unwrap_or_default()
    };
    let declared: HashSet<(&str, &str)> = prog
        .funcs
        .iter()
        .filter_map(|f| {
            f.receiver
                .as_ref()
                .map(|r| (base_type(&r.ty), f.name.as_str()))
        })
        .map(|(t, m)| {
            (
                field_types.keys().find(|k| **k == t).copied().unwrap_or(""),
                m,
            )
        })
        .filter(|(t, _)| !t.is_empty())
        .collect();

    let iface_sigs: HashMap<&str, &Vec<String>> = prog
        .interfaces
        .iter()
        .map(|i| (i.name.as_str(), &i.methods))
        .collect();

    let mut out: Vec<Func> = Vec::new();
    // Each round promotes one level of embedding, so a method reaches an outer
    // type through a chain of embedded fields as well as a single one.
    for _ in 0..8 {
        let mut round: Vec<Func> = Vec::new();
        // Everything visible on a type so far: its own methods plus the
        // forwarders already synthesized for it.
        let have = |ty: &str, m: &str, out: &[Func]| -> bool {
            declared.contains(&(ty, m))
                || out.iter().any(|f| {
                    f.name == m && f.receiver.as_ref().is_some_and(|r| base_type(&r.ty) == ty)
                })
        };
        for t in prog.types.iter() {
            for (field, inner) in embedded(&t.name) {
                let sources: Vec<&Func> = prog
                    .funcs
                    .iter()
                    .filter(|f| {
                        f.receiver
                            .as_ref()
                            .is_some_and(|r| base_type(&r.ty) == inner)
                    })
                    .chain(out.iter().filter(|f| {
                        f.receiver
                            .as_ref()
                            .is_some_and(|r| base_type(&r.ty) == inner)
                    }))
                    .collect();
                for src in sources {
                    if have(&t.name, &src.name, &out) || have(&t.name, &src.name, &round) {
                        continue; // the outer type overrides it
                    }
                    if !prog.promotes_method(&t.name, &src.name) {
                        continue; // ambiguous, or shadowed by a field
                    }
                    round.push(forwarder(&t.name, &field, src));
                }
            }
            // An embedded *interface* (`struct { sort.Interface }`) promotes its
            // method set the same way; the forwarder calls through the field,
            // which dispatches on whatever value it holds.
            for f in &t.fields {
                let Some(sigs) = iface_sigs.get(base_type(&f.ty).as_str()) else {
                    continue;
                };
                if !t.is_embedded(&f.name) {
                    continue; // a named field, not an embedded one
                }
                for sig in *sigs {
                    let src = iface_method_stub(sig);
                    if have(&t.name, &src.name, &out) || have(&t.name, &src.name, &round) {
                        continue;
                    }
                    if !prog.promotes_method(&t.name, &src.name) {
                        continue;
                    }
                    round.push(forwarder(&t.name, &f.name, &src));
                }
            }
        }
        if round.is_empty() {
            break;
        }
        out.extend(round);
    }
    out
}

/// A bodiless method declaration standing for one interface method, decoded
/// from its [`crate::ast::method_sig`] — the shape [`forwarder`] promotes. The
/// encoding keeps no parameter types, so the parameters are untyped; the
/// forwarder only passes them through.
fn iface_method_stub(sig: &str) -> Func {
    let (head, res) = sig.split_once(':').unwrap_or((sig, ""));
    let (name, arity) = head.split_once('/').unwrap_or((head, "0"));
    let results: Vec<String> = match res.is_empty() {
        true => Vec::new(),
        false => res.split(',').map(str::to_string).collect(),
    };
    Func {
        name: name.to_string(),
        receiver: Some(Param {
            name: String::new(),
            ty: String::new(),
        }),
        params: (0..arity.parse().unwrap_or(0))
            .map(|i| Param {
                name: format!("$mp{i}"),
                ty: String::new(),
            })
            .collect(),
        variadic: false,
        result_names: vec![String::new(); results.len()],
        results,
        body: Vec::new(),
        line: 0,
        type_params: Vec::new(),
        inference: Inference::default(),
    }
}

/// `func (r Outer) m(args…) … { [return] r.Inner.m(args…) }` — the body of one
/// promoted method.
fn forwarder(outer: &str, inner: &str, src: &Func) -> Func {
    let recv = "$r".to_string();
    let args: Vec<Expr> = src
        .params
        .iter()
        .map(|p| Expr::Ident(p.name.clone()))
        .collect();
    let call = Expr::Call {
        func: Box::new(Expr::Selector {
            recv: Box::new(Expr::Selector {
                recv: Box::new(Expr::Ident(recv.clone())),
                field: inner.to_string(),
            }),
            field: src.name.clone(),
        }),
        args,
        spread: src.variadic,
        line: src.line,
    };
    let body = if src.results.is_empty() {
        vec![Stmt::ExprStmt(call)]
    } else {
        vec![Stmt::Return(vec![call], src.line)]
    };
    // The forwarder inherits the promoted method's receiver kind. Go promotes a
    // pointer-receiver method into the outer type's *pointer* method set, so
    // `d.Bump()` on an addressable `d` mutates the embedded field; giving the
    // forwarder a value receiver would copy `d` and drop the write.
    let by_pointer = src.receiver.as_ref().is_some_and(|r| r.ty.starts_with('*'));
    Func {
        name: src.name.clone(),
        receiver: Some(Param {
            name: recv,
            ty: if by_pointer {
                format!("*{outer}")
            } else {
                outer.to_string()
            },
        }),
        params: src.params.clone(),
        variadic: src.variadic,
        results: src.results.clone(),
        result_names: vec![String::new(); src.results.len()],
        body,
        line: src.line,
        type_params: Vec::new(),
        inference: Inference::default(),
    }
}

fn compile_with(prog: &Program, debug: bool) -> Result<Chunk, String> {
    host::clear_instances();
    for i in &prog.instances {
        let targs = i.args.iter().map(|a| canonical_ty(a)).collect();
        host::register_instance(i.name.clone(), i.base.clone(), targs);
    }
    compile_program(prog, debug).map_err(|e| match prog.instances.is_empty() {
        true => e,
        false => host::show_instances(&e),
    })
}

fn compile_program(prog: &Program, debug: bool) -> Result<Chunk, String> {
    // Promotion is a source-level rewrite: the forwarders join the program's
    // own functions before anything else looks at the method set.
    // Block scoping is one too: a shadowing declaration is renamed apart
    // from the variable it shadows (`scope::resolve`), so the name-keyed
    // tables below see one variable per name.
    let mut p = prog.clone();
    p.funcs.extend(promoted_methods(prog));
    crate::scope::resolve(&mut p);
    let prog = &p;
    let structs: HashSet<String> = prog.types.iter().map(|t| t.name.clone()).collect();
    let struct_fields: HashMap<String, Vec<(String, String)>> = prog
        .types
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                t.fields
                    .iter()
                    .map(|p| (p.name.clone(), p.ty.clone()))
                    .collect(),
            )
        })
        .collect();

    let mut funcs: HashMap<String, FuncSig> = HashMap::new();
    let mut methods: HashMap<(String, String), usize> = HashMap::new();
    let mut method_nresults: HashMap<(String, String), usize> = HashMap::new();
    let mut method_result_ty: HashMap<(String, String), String> = HashMap::new();
    let mut method_results: HashMap<(String, String), Vec<String>> = HashMap::new();
    let mut method_param_tys: HashMap<(String, String), Vec<String>> = HashMap::new();
    // Methods declared with a *value* receiver (`func (t T)`, not `func (t *T)`).
    // Go binds such a receiver to a copy, so the method cannot mutate the caller's
    // struct; a pointer receiver binds the struct itself and is meant to.
    let mut value_recv_methods: HashSet<(String, String)> = HashSet::new();
    let mut variadic_methods: HashSet<(String, String)> = HashSet::new();
    for f in &prog.funcs {
        match &f.receiver {
            Some(r) => {
                methods.insert((base_type(&r.ty), f.name.clone()), f.params.len());
                method_nresults.insert((base_type(&r.ty), f.name.clone()), f.results.len());
                method_results.insert((base_type(&r.ty), f.name.clone()), f.results.clone());
                method_param_tys.insert(
                    (base_type(&r.ty), f.name.clone()),
                    f.params.iter().map(|p| p.ty.clone()).collect(),
                );
                if let [result] = f.results.as_slice() {
                    method_result_ty.insert((base_type(&r.ty), f.name.clone()), result.clone());
                }
                if !r.ty.starts_with('*') {
                    value_recv_methods.insert((base_type(&r.ty), f.name.clone()));
                }
                if f.variadic {
                    variadic_methods.insert((base_type(&r.ty), f.name.clone()));
                }
            }
            None => {
                funcs.insert(
                    f.name.clone(),
                    FuncSig {
                        arity: f.params.len(),
                        param_tys: f.params.iter().map(|p| p.ty.clone()).collect(),
                        result: f
                            .results
                            .first()
                            .map(|t| numtype_of_ty(t))
                            .unwrap_or(NumType::Unknown),
                        result_ty: f.results.first().cloned().unwrap_or_default(),
                        results: f.results.clone(),
                        nresults: f.results.len(),
                        variadic: f.variadic,
                    },
                );
            }
        }
    }

    // Each concrete type's method set, and each method-bearing interface's — the
    // two halves of Go's interface satisfaction rule, resolved at run time
    // against the table the prologue registers.
    //
    // Go's method-set rule: a type's set holds its value-receiver methods, and
    // the pointer type's holds those plus the pointer-receiver ones. A struct
    // value and a pointer to one carry different runtime tags (`T` / `*T`), so
    // each gets its own set. So does a defined type over a scalar: `&x` is the
    // variable's cell, which enters an interface tagged `*T`. So does a defined
    // composite (`type Stack []int`): `&s` enters an interface as a `*Stack`
    // box around the pointer (`emit_iface_box`), apart from a `Stack` value.
    let mut value_methods: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut all_methods: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for f in &prog.funcs {
        if let Some(r) = &f.receiver {
            let sig = method_sig(&f.name, f.params.len(), &f.results);
            if !r.ty.starts_with('*') {
                value_methods
                    .entry(base_type(&r.ty))
                    .or_default()
                    .push(sig.clone());
            }
            all_methods.entry(base_type(&r.ty)).or_default().push(sig);
        }
    }
    // Go promotes an embedded type's methods into the embedding struct's method
    // set, so a struct satisfies an interface its embedded field implements:
    // an embedded `T` adds `T`'s set to the value set and `*T`'s to the pointer
    // set, and an embedded `*T` adds `*T`'s set to both. A method Go does not
    // promote — ambiguous, or shadowed by a field — is left out. (`prog` already
    // holds the forwarders `promoted_methods` made, so a promoted method
    // resolves at depth 0 here.)
    for _ in 0..prog.types.len() {
        let mut grew = false;
        for t in &prog.types {
            for f in t.fields.iter().filter(|f| t.is_embedded(&f.name)) {
                let inner = base_type(&f.ty);
                let inner_all = all_methods.get(&inner).cloned().unwrap_or_default();
                let to_value = match f.ty.starts_with('*') {
                    true => inner_all.clone(),
                    false => value_methods.get(&inner).cloned().unwrap_or_default(),
                };
                for (set, promoted) in [
                    (&mut value_methods, to_value),
                    (&mut all_methods, inner_all),
                ] {
                    let own = set.entry(t.name.clone()).or_default();
                    for m in promoted {
                        if !own.contains(&m)
                            && matches!(
                                prog.lookup_selector(&t.name, m.split('/').next().unwrap_or("")),
                                crate::ast::Selected::Method { .. }
                            )
                        {
                            own.push(m);
                            grew = true;
                        }
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }
    let mut type_methods: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (ty, ms) in all_methods {
        if structs.contains(&ty) || prog.defined.iter().any(|(n, _)| *n == ty) {
            let value = value_methods.get(&ty).cloned().unwrap_or_default();
            type_methods.insert(ty.clone(), value);
            type_methods.insert(format!("*{ty}"), ms);
        } else {
            type_methods.insert(ty, ms);
        }
    }
    for ms in type_methods.values_mut() {
        ms.sort();
        ms.dedup();
    }
    let mut iface_methods: HashMap<String, Vec<String>> = prog
        .interfaces
        .iter()
        .filter(|i| !i.methods.is_empty())
        .map(|i| {
            let mut ms = i.methods.clone();
            ms.sort();
            ms.dedup();
            (i.name.clone(), ms)
        })
        .collect();
    // `error` is predeclared, so it never appears in `prog.interfaces` — but it
    // is `interface{ Error() string }`, not the empty interface. Leaving it out
    // made `type_to_tag` answer the empty tag, which `emit_type_test` reads as
    // "matches everything": `case error:` then took a `float64`.
    iface_methods
        .entry("error".to_string())
        .or_insert_with(|| vec![method_sig("Error", 0, &["string".to_string()])]);
    // `fmt.Stringer` is `fmt`'s one exported interface, `interface{ String()
    // string }`, and `fmt` is a native package with no source to declare it.
    iface_methods
        .entry("fmt.Stringer".to_string())
        .or_insert_with(|| vec![method_sig("String", 0, &["string".to_string()])]);

    // `type Value any` / `type Shape Drawable` — a type defined over an
    // interface is an interface with the same method set.
    let mut iface_defined: Vec<String> = Vec::new();
    for _ in 0..prog.defined.len() {
        let before = iface_defined.len();
        for (name, base) in &prog.defined {
            let over_iface = matches!(base.as_str(), "any" | "interface{}" | "error")
                || iface_methods.contains_key(base)
                || prog.interfaces.iter().any(|i| i.name == *base)
                || iface_defined.contains(base);
            if over_iface && !iface_defined.contains(name) {
                if let Some(ms) = iface_methods.get(base).cloned() {
                    iface_methods.insert(name.clone(), ms);
                }
                iface_defined.push(name.clone());
            }
        }
        if iface_defined.len() == before {
            break;
        }
    }

    // Every interface name usable as an identity conversion, plus the two
    // predeclared ones (`error` and `any`/`interface{}`) a program never declares.
    let mut iface_names: HashSet<String> = prog.interfaces.iter().map(|i| i.name.clone()).collect();
    iface_names.insert("error".into());
    iface_names.insert("any".into());
    iface_names.insert("fmt.Stringer".into());
    iface_names.extend(iface_defined.iter().cloned());

    let has_ffi = body_has_ffi(&prog.main) || prog.funcs.iter().any(|f| body_has_ffi(&f.body));
    // Package-level names: variables/constants declared at the top level of
    // `main` (which, after linking, holds every package's init-order globals
    // ahead of `main`'s own body). Functions read these as globals.
    let globals = collect_globals(&prog.main);

    // Only a struct with embedded fields can make a selector ambiguous, and
    // only a name some type declares as a field or method can be one.
    let mut member_names: HashSet<&str> = prog
        .funcs
        .iter()
        .filter(|f| f.receiver.is_some())
        .map(|f| f.name.as_str())
        .collect();
    member_names.extend(
        prog.types
            .iter()
            .flat_map(|t| t.fields.iter().map(|f| f.name.as_str())),
    );
    member_names.extend(
        prog.interfaces
            .iter()
            .flat_map(|i| i.methods.iter().filter_map(|m| m.split('/').next())),
    );
    // The untyped integer constants at package level, folded exactly in
    // declaration order. A name declared twice at `main`'s top level (which is
    // the global scope in go-rs) is a variable there too, and is left out.
    let mut top: Vec<&Stmt> = Vec::new();
    flatten_blocks(&prog.main, &mut top);
    let declared = |name: &str| {
        top.iter()
            .filter(|s| match s {
                Stmt::Var { name: n, .. } => n == name,
                Stmt::Short { names, .. } => names.iter().any(|n| n == name),
                _ => false,
            })
            .count()
    };
    let mut const_ints: HashMap<String, i128> = HashMap::new();
    for s in &top {
        if let Stmt::Var {
            name,
            ty: None,
            init: Some(e),
            line,
        } = s
        {
            let is_const = prog
                .untyped_consts
                .iter()
                .any(|(n, l)| n == name && l == line);
            if is_const && declared(name) == 1 {
                if let Some(v) = fold_untyped_int(e, &|n| const_ints.get(n).copied()) {
                    const_ints.insert(name.clone(), v);
                }
            }
        }
    }

    let ambiguous_selectors: HashSet<(String, String)> = prog
        .types
        .iter()
        .filter(|t| !t.embedded.is_empty())
        .flat_map(|t| member_names.iter().map(move |n| (t, *n)))
        .filter(|(t, n)| prog.lookup_selector(&t.name, n) == crate::ast::Selected::Ambiguous)
        .map(|(t, n)| (t.name.clone(), n.to_string()))
        .collect();

    // Tell the runtime which fields a struct value-copy must recurse into: those
    // declared as a struct type by value. A `*T` field keeps its raw `*` here, so
    // it is not in the plan and stays aliased — Go copies a pointer, not what it
    // points at.
    // A fixed-size array field is a value too, and the plan carries its written
    // type so the copy knows whether the array's own elements are values. A
    // field of a defined array type (`g Grid` for `type Grid [3][3]int`) is
    // an array too: the host resolves the name to its base when it copies.
    host::set_struct_field_types(struct_fields.clone());
    host::set_defined_bases(prog.defined.iter().cloned().collect());
    let is_array_ty = |ty: &str| {
        let mut t = ty;
        for _ in 0..=prog.defined.len() {
            match prog.defined.iter().find(|(n, _)| n == t) {
                Some((_, base)) if base != t => t = base,
                _ => break,
            }
        }
        array_elem_ty(t).is_some()
    };
    host::set_struct_plan(
        struct_fields
            .iter()
            .map(|(name, fields)| {
                (
                    name.clone(),
                    fields
                        .iter()
                        .filter(|(_, ty)| structs.contains(ty.as_str()) || is_array_ty(ty))
                        .map(|(f, ty)| (f.clone(), ty.clone()))
                        .collect(),
                )
            })
            .collect(),
    );

    let mut c = Compiler {
        b: ChunkBuilder::new(),
        discard_print: false,
        scope: None,
        types: HashMap::new(),
        decl_types: HashMap::new(),
        funcs,
        globals,
        structs,
        struct_fields,
        struct_tparams: prog
            .types
            .iter()
            .filter(|t| !t.type_params.is_empty())
            .map(|t| (t.name.clone(), t.type_params.clone()))
            .collect(),
        methods,
        value_recv_methods,
        ptr_struct_vars: HashSet::new(),
        unwinding: false,
        variadic_methods,
        method_nresults,
        method_result_ty,
        method_results,
        method_param_tys,
        iface_methods,
        iface_names,
        defined_types: prog
            .defined
            .iter()
            .filter(|(n, _)| !iface_defined.contains(n))
            .cloned()
            .collect(),
        loops: Vec::new(),
        main_exits: Vec::new(),
        labels: HashMap::new(),
        gotos: Vec::new(),
        branch_labels: HashSet::new(),
        temp_counter: 0,
        lambdas: Vec::new(),
        closure_vars: HashMap::new(),
        cell_ptrs: HashSet::new(),
        ambiguous_selectors,
        const_ints,
        addr_writebacks: Vec::new(),
        ptr_aliases: HashMap::new(),
        call_depth: 0,
        active_captures: HashMap::new(),
        debug,
        has_ffi,
        selects: false,
        fn_has_defer: false,
        uses_panic: body_uses_panic(&prog.main)
            || prog.funcs.iter().any(|f| body_uses_panic(&f.body)),
        panic_jumps: Vec::new(),
        boxed: HashSet::new(),
        global_cells: HashSet::new(),
        addr_cells: HashSet::new(),
        addr_untyped: HashSet::new(),
        global_addr_cells: HashSet::new(),
        ptr_types: HashMap::new(),
        escape: crate::escape::Escape::analyze(prog),
        stack_slices: HashSet::new(),
        generic_fns: prog
            .funcs
            .iter()
            .filter(|f| f.receiver.is_none() && !f.type_params.is_empty())
            .map(|f| {
                (
                    f.name.clone(),
                    GenericFn {
                        tparams: f.type_params.clone(),
                        param_tys: f.inference.params.clone(),
                        cores: f.inference.cores.clone(),
                        variadic: f.variadic,
                    },
                )
            })
            .collect(),
        cur_tparams: Vec::new(),
        cur_cores: Vec::new(),
        explicit_targs: None,
        yield_reads_globals: false,
        active_cell_captures: HashSet::new(),
        named_results: Vec::new(),
        fn_results: Vec::new(),
        global_tys: HashMap::new(),
    };

    // ── main body (global scope) ──
    // A program that uses panic/recover routes runtime faults (divide-by-zero,
    // index-out-of-range, nil dereference) through the recoverable panic path.
    if c.uses_panic {
        c.b.emit(Op::CallBuiltin(host::GSET_PANIC_MODE, 0), 0);
        c.b.emit(Op::Pop, 0);
    }
    // A `select` needs its two never-ready channels before any goroutine
    // reaches it. Whether one is compiled is known only at the end, where the
    // code making them is emitted and this jump is pointed at it.
    let select_init = c.b.emit(Op::Jump(0), 0);
    let prologue = c.b.current_pos();
    // Publish every concrete type's method set, which is the half of Go's
    // interface satisfaction rule the run time has to look up. A program with no
    // methods at all registers nothing; one with methods pays a constant load
    // and a call per type, once, in the prologue. (It cannot be gated on the
    // program naming an interface: `error` is predeclared, so every program can
    // test against one without declaring anything.)
    for i in &prog.instances {
        for text in [&i.name, &i.base].into_iter().chain(&i.args) {
            let text = c.b.add_constant(Value::str(canonical_ty(text)));
            c.b.emit(Op::LoadConst(text), 0);
        }
        let argc = i.args.len() as u8 + 2;
        c.b.emit(Op::CallBuiltin(host::GREG_INSTANCE, argc), 0);
        c.b.emit(Op::Pop, 0);
    }
    if !type_methods.is_empty() {
        for (ty, ms) in &type_methods {
            let t = c.b.add_constant(Value::str(ty.clone()));
            c.b.emit(Op::LoadConst(t), 0);
            let m = c.b.add_constant(Value::str(ms.join(",")));
            c.b.emit(Op::LoadConst(m), 0);
            c.b.emit(Op::CallBuiltin(host::GREG_METHODS, 2), 0);
            c.b.emit(Op::Pop, 0);
        }
    }
    // A global some closure captures — in `main` or in any function — lives
    // in a cell from its declaration on, so the closure and every function
    // that reads or writes the global share it (see `global_cells`).
    c.global_cells = global_cells(prog, &c.globals);
    c.boxed = boxed_vars(&[], &prog.main);
    // A scalar global whose address is taken in any function lives in a cell
    // too; `main`'s own scalars are found the same way.
    let main_decls = c.scalar_decls(&[], &prog.main);
    let mut taken = addr_taken_names(&prog.main);
    for f in &prog.funcs {
        taken.extend(addr_taken_names(&f.body));
    }
    c.global_addr_cells = taken
        .iter()
        .filter(|n| main_decls.contains(*n) && c.globals.contains(*n))
        .cloned()
        .collect();
    c.global_cells.extend(c.global_addr_cells.iter().cloned());
    (c.addr_cells, c.addr_untyped) = c.addr_scalar_vars(&[], &prog.main);
    c.stack_slices = c.escape.non_escaping(&[], &[], &prog.main, true);
    c.boxed.extend(c.addr_cells.iter().cloned());
    c.boxed.extend(c.global_cells.iter().cloned());
    c.fn_has_defer = body_has_defer(&prog.main);
    if c.fn_has_defer {
        c.b.emit(Op::CallBuiltin(host::GDEFER_ENTER, 0), 0);
        c.emit_declare(DEFER_FRAME, 0);
    }
    for s in &prog.main {
        c.stmt(s)?;
        c.record_global_tys(s);
    }
    c.resolve_gotos()?;
    // `return` inside `main`, and any panic unwind, jump here; run any deferred
    // calls (a deferred `recover()` may clear the panic), then fall off.
    let end = c.b.current_pos();
    let exits = std::mem::take(&mut c.main_exits);
    let panics = std::mem::take(&mut c.panic_jumps);
    for op in exits.into_iter().chain(panics) {
        c.b.patch_jump(op, end);
    }
    if c.fn_has_defer {
        c.emit_defer_drain();
        c.emit_get(DEFER_FRAME, 0);
        c.b.emit(Op::CallBuiltin(host::GDEFER_LEAVE, 1), 0);
        c.b.emit(Op::Pop, 0);
        c.fn_has_defer = false;
    }
    // A panic that reached `main` unrecovered is fatal (prints + exits non-zero).
    if c.uses_panic {
        c.emit_fatal_panic(false, 0);
    }

    // ── subroutine bodies, emitted after main and jumped over ──
    {
        let skip = c.b.emit(Op::Jump(0), 0);
        // The subroutine a call through a nil func value lands in: the panic
        // is already raised, so the call has only to return.
        let nil_entry = c.b.current_pos();
        let nil_idx = c.b.add_name("$nilfunc");
        c.b.add_sub_entry(nil_idx, nil_entry);
        host::set_nil_func(nil_idx as i64);
        c.b.emit(Op::LoadUndef, 0);
        c.b.emit(Op::ReturnValue, 0);
        for f in &prog.funcs {
            c.compile_func(f)?;
        }
        // Compile every collected lambda; compiling one may append more (a
        // nested closure), so iterate by index until the list stops growing.
        let mut i = 0;
        while i < c.lambdas.len() {
            c.compile_lambda(i)?;
            i += 1;
        }
        let mut init_at = prologue;
        if c.selects {
            init_at = c.b.current_pos();
            for never in [NIL_RECV_CHAN, NIL_SEND_CHAN] {
                c.b.emit(Op::LoadInt(0), 0);
                c.b.emit(Op::ChanMake, 0);
                let idx = c.b.add_name(never);
                c.b.emit(Op::SetVar(idx), 0);
            }
            c.b.emit(Op::Jump(prologue), 0);
        }
        c.b.patch_jump(select_init, init_at);
        let after = c.b.current_pos();
        c.b.patch_jump(skip, after);
    }

    Ok(c.b.build())
}

impl Compiler {
    /// Record the static type of each name `s` (a statement at the top of
    /// `main`) declares, once [`Self::stmt`] has lowered it — see
    /// [`Self::global_tys`].
    fn record_global_tys(&mut self, s: &Stmt) {
        for name in collect_globals(std::slice::from_ref(s)) {
            if self.global_tys.contains_key(&name) {
                continue;
            }
            let nt = self.types.get(&name).copied().unwrap_or(NumType::Unknown);
            let decl = self.decl_types.get(&name).cloned().unwrap_or_default();
            let ptr = self.ptr_types.get(&name).cloned();
            self.global_tys.insert(name, (nt, decl, ptr));
        }
    }

    /// Start a function body's symbol table from the package block's: every
    /// global's recorded type. A parameter or local of the same name is
    /// inserted after, so it shadows the global as Go's scoping does.
    fn seed_global_tys(&mut self) {
        for (name, (nt, decl, ptr)) in &self.global_tys {
            if *nt != NumType::Unknown {
                self.types.insert(name.clone(), *nt);
            }
            if !decl.is_empty() {
                self.decl_types.insert(name.clone(), decl.clone());
            }
            if let Some(p) = ptr {
                self.ptr_types.insert(name.clone(), p.clone());
            }
        }
    }

    fn compile_func(&mut self, f: &Func) -> Result<(), String> {
        let entry = self.b.current_pos();
        let name_idx = self.b.add_name(&sub_name(f));
        self.b.add_sub_entry(name_idx, entry);

        let mut scope = Scope::new();
        self.types.clear();
        self.decl_types.clear();
        self.ptr_types.clear();
        self.seed_global_tys();
        // Names bound to a function literal are per *function*, like the slots
        // they live in. Carrying them across a body made a parameter dispatch
        // to whatever lambda an unrelated function had bound to that name:
        // `apply(f func(int) int, v int)` answered with `main`'s `f` rather than
        // the closure it was handed.
        self.closure_vars.clear();
        self.ptr_aliases.clear();
        self.cell_ptrs = f
            .receiver
            .iter()
            .chain(&f.params)
            .filter(|p| p.ty.starts_with('*') && self.defined_types.contains_key(&base_type(&p.ty)))
            .map(|p| p.name.clone())
            .collect();

        // A method binds its receiver to slot 0; parameters follow.
        let mut slot = 0u16;
        if let Some(r) = &f.receiver {
            if r.ty.starts_with('*') {
                self.ptr_types.insert(r.name.clone(), r.ty.clone());
            }
            scope.slots.insert(r.name.clone(), slot);
            self.types.insert(r.name.clone(), numtype_of_ty(&r.ty));
            self.decl_types.insert(r.name.clone(), base_type(&r.ty));
            slot += 1;
        }
        for (n, p) in f.params.iter().enumerate() {
            scope.slots.insert(p.name.clone(), slot);
            // `Param::ty` of a variadic parameter is its *element* type — the
            // call site needs that to build the trailing slice — but inside the
            // body the name is bound to the slice, so that is the type recorded
            // here. Without the distinction `xs ...int` reads as a plain `int`,
            // and anything deciding by static type treats the slice handle as
            // the number it is stored as.
            let ty = if f.variadic && n + 1 == f.params.len() {
                format!("[]{}", base_type(&p.ty))
            } else {
                base_type(&p.ty)
            };
            self.types.insert(p.name.clone(), numtype_of_ty(&ty));
            if p.ty.starts_with('*') {
                self.ptr_types.insert(p.name.clone(), p.ty.clone());
            }
            self.decl_types.insert(p.name.clone(), ty);
            slot += 1;
        }
        scope.next_slot = slot;
        self.scope = Some(scope);

        // Named results become zero-initialized locals the body may read/assign.
        self.fn_results = f.results.clone();
        self.named_results = if f.result_names.iter().any(|n| !n.is_empty()) {
            f.result_names.clone()
        } else {
            Vec::new()
        };

        // Params/locals captured by a nested closure are boxed (shared cells).
        // Named results participate too (a deferred closure may capture them), so
        // include them in the capture analysis.
        let mut real_params: Vec<Param> = Vec::new();
        if let Some(r) = &f.receiver {
            real_params.push(r.clone());
        }
        real_params.extend(f.params.iter().cloned());
        let mut analysis_params = real_params.clone();
        for (name, ty) in f.result_names.iter().zip(&f.results) {
            if !name.is_empty() {
                analysis_params.push(Param {
                    name: name.clone(),
                    ty: ty.clone(),
                });
            }
        }
        self.boxed = boxed_vars(&analysis_params, &f.body);
        self.stack_slices = {
            let mut ps: Vec<Param> = f.receiver.iter().cloned().collect();
            ps.extend(f.params.iter().cloned());
            self.escape
                .non_escaping(&ps, &f.result_names, &f.body, false)
        };
        let addr_params: Vec<Param> = if f.variadic {
            analysis_params[..real_params.len().saturating_sub(1)].to_vec()
        } else {
            analysis_params.clone()
        };
        self.cur_tparams = f.type_params.clone();
        self.cur_cores = f.inference.cores.clone();
        (self.addr_cells, self.addr_untyped) = self.addr_scalar_vars(&addr_params, &f.body);
        self.boxed.extend(self.addr_cells.iter().cloned());

        // Prologue: pop args into their slots. The last argument is on top of
        // the stack, so bind slots high-to-low (receiver deepest, at slot 0).
        for i in (0..slot).rev() {
            self.b.emit(Op::SetSlot(i), f.line);
        }
        self.box_params(&real_params);

        // A generic function (or a method of a generic type) binds the type
        // arguments its caller resolved into locals `$T_<param>`.
        if !f.type_params.is_empty() {
            for (i, tp) in f.type_params.iter().enumerate() {
                match &f.receiver {
                    // A method's come from the receiver, which recorded the
                    // arguments it was instantiated with.
                    Some(r) => {
                        self.emit_get(&r.name, f.line);
                        self.b.emit(Op::LoadInt(i as i64), f.line);
                        self.b.emit(Op::CallBuiltin(host::GRECV_TARG, 2), f.line);
                    }
                    None => {
                        self.b.emit(Op::LoadInt(i as i64), f.line);
                        self.b.emit(Op::CallBuiltin(host::GTARG, 1), f.line);
                    }
                }
                let v = format!("$T_{tp}");
                self.types.insert(v.clone(), NumType::Str);
                self.decl_types.insert(v.clone(), "string".to_string());
                self.emit_declare(&v, f.line);
            }
            if f.receiver.is_none() {
                self.b.emit(Op::LoadInt(-1), f.line);
                self.b.emit(Op::CallBuiltin(host::GTARG, 1), f.line);
                self.b.emit(Op::Pop, f.line);
            }
        }
        self.bind_named_results(&f.results, &f.result_names, f.line)?;

        self.fn_has_defer = body_has_defer(&f.body);
        self.panic_jumps.clear();
        if self.fn_has_defer {
            self.b.emit(Op::CallBuiltin(host::GDEFER_ENTER, 0), f.line);
            self.emit_declare(DEFER_FRAME, f.line);
        }

        for s in &f.body {
            self.stmt(s)?;
        }
        self.resolve_gotos()?;
        // Fall-off: return the named results (their current values, possibly set
        // by a deferred func) or nil for unnamed results.
        if self.named_results.is_empty() {
            self.b.emit(Op::LoadUndef, f.line);
            self.emit_return(f.line);
        } else {
            self.emit_named_return(f.line);
        }
        self.emit_panic_epilogue(&f.results, f.line);

        self.fn_has_defer = false;
        self.cur_tparams = Vec::new();
        self.cur_cores = Vec::new();
        self.stack_slices = HashSet::new();
        self.boxed = HashSet::new();
        self.addr_cells = HashSet::new();
        self.named_results = Vec::new();
        self.fn_results = Vec::new();
        self.scope = None;
        Ok(())
    }

    /// Lower a function literal: emit its closure value (captured variables +
    /// lambda id) and register the lambda for later subroutine compilation.
    /// Returns the lambda id (for static closure-call dispatch).
    fn emit_funclit(
        &mut self,
        params: &[Param],
        body: &[Stmt],
        variadic: bool,
        results: &[String],
        result_names: &[String],
    ) -> i64 {
        let mut captures = self.free_vars(params, body);
        // A literal inside a generic function reads the function's type
        // arguments as it does any captured variable.
        for tp in &self.cur_tparams {
            let v = format!("$T_{tp}");
            if !captures.contains(&v) {
                captures.push(v);
            }
        }
        let id = self.lambdas.len() as i64;
        // Build the closure: push each captured value, then the target lambda's
        // subroutine name-index (so a dynamically-dispatched call can resolve it).
        // A by-reference (boxed) capture forwards the shared cell handle (raw),
        // so writes on either side propagate; a by-value capture forwards a copy.
        let cell_captures: Vec<bool> = captures.iter().map(|c| self.is_boxed(c)).collect();
        for c in &captures {
            if self.is_boxed(c) {
                self.emit_get_raw(c, 0);
            } else {
                self.emit_get(c, 0);
            }
        }
        let nidx = self.b.add_name(&format!("$lambda_{id}"));
        self.b.emit(Op::LoadInt(nidx as i64), 0);
        self.b.emit(
            Op::CallBuiltin(host::GCLOSURE_NEW, captures.len() as u8 + 1),
            0,
        );
        let addr_captures: Vec<bool> = captures.iter().map(|c| self.is_addr_cell(c)).collect();
        let capture_types = captures
            .iter()
            .map(|c| self.decl_types.get(c).cloned().unwrap_or_default())
            .collect();
        let capture_ptr_types = captures
            .iter()
            .map(|c| self.ptr_types.get(c).cloned())
            .collect();
        self.lambdas.push(LambdaInfo {
            capture_ptr_types,
            tparams: self.cur_tparams.clone(),
            cores: self.cur_cores.clone(),
            stack_slices: self.stack_slices.clone(),
            params: params.to_vec(),
            body: body.to_vec(),
            variadic,
            nresults: results.len(),
            results: results.to_vec(),
            result_names: result_names.to_vec(),
            captures,
            cell_captures,
            addr_captures,
            capture_types,
        });
        id
    }

    /// Patch every `goto` of the body just emitted to its label, and start the
    /// next body with none. A label is scoped to its function, so a body's
    /// label table never outlives it. As in Go, a `goto` to a label the body
    /// does not define is an error, and so is a label nothing uses.
    fn resolve_gotos(&mut self) -> Result<(), String> {
        let labels = std::mem::take(&mut self.labels);
        let mut used = std::mem::take(&mut self.branch_labels);
        for (name, j, line) in std::mem::take(&mut self.gotos) {
            let (target, _) = *labels
                .get(&name)
                .ok_or_else(|| format!("go-rs: label `{name}` not defined (line {line})"))?;
            self.b.patch_jump(j, target);
            used.insert(name);
        }
        let mut unused: Vec<(&String, u32)> = labels
            .iter()
            .filter(|(name, _)| !used.contains(*name))
            .map(|(name, &(_, line))| (name, line))
            .collect();
        unused.sort_by_key(|&(_, line)| line);
        if let Some((name, line)) = unused.first() {
            return Err(format!(
                "go-rs: label `{name}` defined and not used (line {line})"
            ));
        }
        Ok(())
    }

    /// Return from the current function: run any deferred calls (LIFO), drop the
    /// defer frame, then `ReturnValue`. The return value is already on the stack;
    /// the drain is stack-neutral above it.
    fn emit_return(&mut self, line: u32) {
        if self.fn_has_defer {
            self.emit_defer_drain();
            self.emit_get(DEFER_FRAME, line);
            self.b.emit(Op::CallBuiltin(host::GDEFER_LEAVE, 1), line);
            self.b.emit(Op::Pop, line);
        }
        self.emit_goroutine_panic_exit(line);
        self.b.emit(Op::ReturnValue, line);
    }

    /// Return the current values of the named results. Deferred calls run *first*
    /// (a deferred `recover()` may assign a named result), so the values are read
    /// after the drain — this is why a named-result return can't reuse the
    /// value-on-stack-then-drain shape of [`Self::emit_return`].
    fn emit_named_return(&mut self, line: u32) {
        if self.fn_has_defer {
            self.emit_defer_drain();
            self.emit_get(DEFER_FRAME, line);
            self.b.emit(Op::CallBuiltin(host::GDEFER_LEAVE, 1), line);
            self.b.emit(Op::Pop, line);
        }
        self.emit_goroutine_panic_exit(line);
        let names = self.named_results.clone();
        if names.len() >= 2 {
            let _ = self.emit_lit_chunked(host::GSLICE_LIT, 0, 1, names.len(), line, |c, i| {
                c.emit_get(&names[i], line);
                Ok(())
            });
        } else if let Some(r) = names.first() {
            self.emit_get(r, line);
        } else {
            self.b.emit(Op::LoadUndef, line);
        }
        self.b.emit(Op::ReturnValue, line);
    }

    /// Emit a function's panic epilogue (the target of its `panic` sites and
    /// post-call unwind checks): drain this frame's defers — a deferred
    /// `recover()` may clear the panic — drop the frame, and return nil. If the
    /// panic is still live, the caller's post-call check propagates it. Emitted
    /// after the normal fall-off, so it is only reachable by an unwind jump.
    fn emit_panic_epilogue(&mut self, results: &[String], line: u32) {
        if self.panic_jumps.is_empty() {
            return;
        }
        let ep = self.b.current_pos();
        let jumps = std::mem::take(&mut self.panic_jumps);
        for j in jumps {
            self.b.patch_jump(j, ep);
        }
        // A named-result function returns its results' current values (a deferred
        // `recover()` may have assigned them). An unnamed-result function returns
        // the result types' zero values so a recovered call still has the right
        // shape.
        self.unwinding = true;
        if !self.named_results.is_empty() {
            self.emit_named_return(line);
            self.unwinding = false;
            return;
        }
        if results.len() >= 2 {
            let results = results.to_vec();
            let _ = self.emit_lit_chunked(host::GSLICE_LIT, 0, 1, results.len(), line, |c, i| {
                c.emit_zero(&results[i], line);
                Ok(())
            });
        } else if let Some(ty) = results.first() {
            self.emit_zero(ty, line);
        } else {
            self.b.emit(Op::LoadUndef, line);
        }
        self.emit_return(line);
        self.unwinding = false;
    }

    /// On the panic epilogue's return path, once the deferred calls have run:
    /// a panic still live in a goroutine's entry function is fatal
    /// ([`host::GPANIC_GOROUTINE_EXIT`]). Every other return emits nothing.
    fn emit_goroutine_panic_exit(&mut self, line: u32) {
        if self.unwinding {
            self.emit_fatal_panic(true, line);
        }
    }

    /// A panic still live here is fatal ([`host::GPANIC_FINISH`]). Go prints
    /// an `error` through `Error()` and a `Stringer` through `String()`, so
    /// when the program has such a type the value is moved aside
    /// ([`host::GPANIC_FATAL`]) and rendered by `$stringify` first. That call
    /// is a plain `Call` with no unwind check: the panic is no longer in
    /// flight, and there is no epilogue left to unwind to.
    fn emit_fatal_panic(&mut self, in_goroutine: bool, line: u32) {
        if !self.funcs.contains_key("$stringify") {
            let finish = match in_goroutine {
                true => host::GPANIC_GOROUTINE_EXIT,
                false => host::GPANIC_FINISH,
            };
            self.b.emit(Op::CallBuiltin(finish, 0), line);
            self.b.emit(Op::Pop, line);
            return;
        }
        self.b.emit(Op::LoadInt(in_goroutine as i64), line);
        self.b.emit(Op::CallBuiltin(host::GPANIC_FATAL, 1), line);
        let skip = self.b.emit(Op::JumpIfFalse(0), line);
        let idx = self.b.add_name("$stringify");
        // The panics a deferred call superseded print above this one, each
        // through `Error()` / `String()` as well.
        let render = self.b.current_pos();
        self.b
            .emit(Op::CallBuiltin(host::GPANIC_CHAIN_TODO, 0), line);
        let rendered = self.b.emit(Op::JumpIfFalse(0), line);
        self.b
            .emit(Op::CallBuiltin(host::GPANIC_CHAIN_NEXT, 0), line);
        self.b.emit(Op::Call(idx, 1), line);
        self.b
            .emit(Op::CallBuiltin(host::GPANIC_CHAIN_RENDER, 1), line);
        self.b.emit(Op::Pop, line);
        self.b.emit(Op::Jump(render), line);
        let done = self.b.current_pos();
        self.b.patch_jump(rendered, done);
        self.b
            .emit(Op::CallBuiltin(host::GPANIC_FATAL_VALUE, 0), line);
        self.b.emit(Op::Call(idx, 1), line);
        self.b.emit(Op::CallBuiltin(host::GPANIC_FINISH, 1), line);
        self.b.emit(Op::Pop, line);
        let end = self.b.current_pos();
        self.b.patch_jump(skip, end);
    }

    /// After a user-function call, if a panic is now propagating, jump to the
    /// current function's panic epilogue (which drains defers and returns),
    /// carrying the unwind up the call chain. No-op unless the program panics.
    fn emit_panic_check(&mut self, line: u32) {
        if !self.uses_panic {
            return;
        }
        self.b.emit(Op::CallBuiltin(host::GPANIC_ACTIVE, 0), line);
        let j = self.b.emit(Op::JumpIfTrue(0), line);
        self.panic_jumps.push(j);
    }

    /// Emit the deferred-call drain loop: `while GDEFER_LEN() > 0 { c := pop; c() }`.
    /// Each deferred closure takes no arguments (its call was snapshotted at
    /// `defer` time), so it is invoked as `c(self=c)` via `Op::CallDynamic`.
    fn emit_defer_drain(&mut self) {
        let start = self.b.current_pos();
        self.emit_get(DEFER_FRAME, 0);
        self.b.emit(Op::CallBuiltin(host::GDEFER_LEN, 1), 0);
        let done = self.b.emit(Op::JumpIfFalse(0), 0);
        self.emit_get(DEFER_FRAME, 0);
        self.b.emit(Op::CallBuiltin(host::GDEFER_POP, 1), 0);
        self.emit_set("$dcpop", 0);
        // Park any propagating panic across the call: a deferred function runs
        // normally in Go, so the post-call unwind checks inside it must not see
        // the panic it was deferred for. Park records this frame's depth, which
        // is what lets `recover()` tell its *direct* deferred caller from a
        // helper that deferred function called in turn.
        self.b.emit(Op::CallBuiltin(host::GDEFER_PARK, 0), 0);
        self.b.emit(Op::Pop, 0);
        self.emit_get("$dcpop", 0); // the closure, as its own "self"
        self.emit_get("$dcpop", 0);
        self.b.emit(Op::CallBuiltin(host::GCLOSURE_NAMEIDX, 1), 0);
        self.b.emit(Op::CallDynamic(1), 0);
        self.b.emit(Op::Pop, 0); // discard the deferred call's result
        self.b.emit(Op::CallBuiltin(host::GDEFER_UNPARK, 0), 0);
        self.b.emit(Op::Pop, 0);
        self.b.emit(Op::Jump(start), 0);
        let end = self.b.current_pos();
        self.b.patch_jump(done, end);
    }

    /// Lower `defer <call>`: snapshot the callee value (a method receiver or a
    /// func-valued variable) and every argument into temporaries *now*, then push
    /// a zero-argument closure that re-invokes the call over those snapshots. The
    /// closure runs at function return via [`Self::emit_defer_drain`].
    fn compile_defer(&mut self, call: &Expr, line: u32) -> Result<(), String> {
        self.emit_snapshot_call(call, "defer", line)?;
        self.emit_get(DEFER_FRAME, line);
        self.b.emit(Op::CallBuiltin(host::GDEFER_PUSH, 2), line);
        self.b.emit(Op::Pop, line);
        Ok(())
    }

    /// Push a zero-argument closure that makes `call` later: the callee's
    /// receiver or func value and every argument are evaluated *now*, into
    /// temporaries the closure captures, which is when Go evaluates them for
    /// both `defer` and `go`. Returns the closure's lambda id.
    fn emit_snapshot_call(&mut self, call: &Expr, stmt: &str, line: u32) -> Result<i64, String> {
        let Expr::Call {
            func, args, spread, ..
        } = call
        else {
            return Err(format!(
                "go-rs: `{stmt}` requires a function call (line {line})"
            ));
        };
        let n = self.temp_counter;
        self.temp_counter += 1;

        // Snapshot list: (temp name, expression, by_ref). `by_ref` snapshots keep
        // reference semantics (no struct copy) — a method receiver, so a deferred
        // pointer-receiver call sees mutations made after the `defer` (Go captures
        // the receiver pointer). Arguments are copied (Go evaluates them now).
        let mut temps: Vec<(String, Expr, bool)> = Vec::new();

        // Classify the callee. Package calls (`fmt.Println`), top-level funcs, and
        // builtins are referenced by name (they don't change); a method receiver
        // or a func-valued variable is snapshotted.
        let new_func: Expr = match func.as_ref() {
            Expr::Selector { recv, field } => {
                if matches!(recv.as_ref(), Expr::Ident(p) if is_package(p)) {
                    (**func).clone()
                } else {
                    let rt = format!("$dfr{n}");
                    temps.push((rt.clone(), (**recv).clone(), true));
                    Expr::Selector {
                        recv: Box::new(Expr::Ident(rt)),
                        field: field.clone(),
                    }
                }
            }
            Expr::Ident(name)
                if self.funcs.contains_key(name) || is_builtin_call(name) || name == "close" =>
            {
                (**func).clone()
            }
            Expr::Ident(name) => {
                let ft = format!("$dff{n}");
                temps.push((ft.clone(), Expr::Ident(name.clone()), true));
                Expr::Ident(ft)
            }
            other => other.clone(),
        };

        // Snapshot the arguments (by value).
        let mut new_args = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let at = format!("$dfa{n}_{i}");
            temps.push((at.clone(), a.clone(), false));
            new_args.push(Expr::Ident(at));
        }

        // Evaluate each snapshot into its temporary local (recording types so the
        // deferred closure's body dispatches methods/func-values correctly).
        for (tname, texpr, by_ref) in &temps {
            let nt = self.infer(texpr);
            let dt = self.type_name(texpr);
            if *by_ref {
                self.expr(texpr)?;
            } else {
                self.emit_value(texpr)?;
            }
            self.types.insert(tname.clone(), nt);
            self.decl_types.insert(tname.clone(), dt);
            self.emit_set(tname, line);
        }

        // Build `func() { new_func(new_args) }`, capturing the snapshots by value,
        // and push it onto the current defer frame.
        let body = vec![Stmt::ExprStmt(Expr::Call {
            func: Box::new(new_func),
            args: new_args,
            spread: *spread,
            line,
        })];
        Ok(self.emit_funclit(&[], &body, false, &[], &[]))
    }

    /// Emit a call to a closure whose value is already on the stack (as the
    /// deepest argument, "self"): evaluate the args and call `$lambda_id`.
    fn emit_closure_call(
        &mut self,
        id: i64,
        args: &[Expr],
        spread: bool,
        line: u32,
    ) -> Result<(), String> {
        let (param_tys, variadic) = self.lambda_sig(id);
        let argc = self.emit_call_operands(&param_tys, variadic, args, spread, "closure", line)?;
        let idx = self.b.add_name(&format!("$lambda_{id}"));
        self.b.emit(Op::Call(idx, argc as u8 + 1), line);
        self.emit_panic_check(line);
        Ok(())
    }

    /// Whether `name` in a value position is a declared function rather than a
    /// variable — a local, a capture or a package-level `var` of the same name
    /// shadows it, as it does in Go.
    fn is_func_value(&self, name: &str) -> bool {
        self.funcs.contains_key(name)
            && !self.is_enclosing_var(name)
            && !self.scope.as_ref().is_some_and(|s| s.has(name))
    }

    /// Emit a declared function as a *value*: a closure that forwards to it.
    ///
    /// The forwarding is not indirection for its own sake. `Op::CallDynamic`
    /// enters a subroutine whose slot 0 holds the closure itself, which is true
    /// of a `$lambda_N` and false of a declared function, where slot 0 is the
    /// first parameter — so a declared function cannot be the target of a
    /// dynamic call at all. A synthesized literal with the same signature can,
    /// and it is the shape a method value already takes.
    fn emit_func_value(&mut self, name: &str) -> Result<i64, String> {
        let sig = &self.funcs[name];
        let (arity, variadic, nresults) = (sig.arity, sig.variadic, sig.nresults);
        let param_tys = sig.param_tys.clone();
        let params: Vec<Param> = (0..arity)
            .map(|i| Param {
                // Cannot collide with anything the program wrote.
                name: format!("$fv{i}"),
                ty: param_tys.get(i).cloned().unwrap_or_default(),
            })
            .collect();
        let args: Vec<Expr> = params.iter().map(|p| Expr::Ident(p.name.clone())).collect();
        let call = Expr::Call {
            func: Box::new(Expr::Ident(name.to_string())),
            args,
            // The wrapper's own trailing parameter is already the packed slice,
            // so the forward spreads it rather than packing it a second time.
            spread: variadic,
            line: 0,
        };
        let body = match nresults {
            0 => vec![Stmt::ExprStmt(call)],
            _ => vec![Stmt::Return(vec![call], 0)],
        };
        let unknown = vec![String::new(); nresults];
        Ok(self.emit_funclit(&params, &body, variadic, &unknown, &unknown))
    }

    /// A collected lambda's parameter types and whether the last one is variadic.
    fn lambda_sig(&self, id: i64) -> (Vec<String>, bool) {
        match self.lambdas.get(id as usize) {
            Some(l) => (
                l.params.iter().map(|p| p.ty.clone()).collect(),
                l.variadic && !l.params.is_empty(),
            ),
            None => (Vec::new(), false),
        }
    }

    /// Push a call's operands and return how many landed on the stack (the
    /// callee's arity). The declared parameter types are known here, so an
    /// untyped constant argument converts to the parameter's type; a variadic
    /// callee takes one operand per fixed parameter and a *slice* of the rest,
    /// which is what the trailing parameter is bound to inside the body. For
    /// `f(a, xs...)` the already-a-slice argument is passed through.
    fn emit_call_operands(
        &mut self,
        param_tys: &[String],
        variadic: bool,
        args: &[Expr],
        spread: bool,
        what: &str,
        line: u32,
    ) -> Result<usize, String> {
        if !variadic {
            for (i, a) in args.iter().enumerate() {
                self.emit_arg(a, param_tys.get(i))?;
            }
            return Ok(args.len());
        }
        let fixed = param_tys.len() - 1;
        if args.len() < fixed {
            return Err(format!(
                "go-rs: {what} needs at least {fixed} argument(s), got {} (line {line})",
                args.len()
            ));
        }
        for (i, a) in args[..fixed].iter().enumerate() {
            self.emit_arg(a, param_tys.get(i))?;
        }
        if spread {
            self.emit_value(&args[fixed])?;
        } else if args.len() == fixed {
            // No trailing arguments: the parameter is a nil slice, as in Go.
            let elem = param_tys.last().cloned().unwrap_or_default();
            self.emit_zero(&format!("[]{elem}"), line);
        } else {
            let rest = args[fixed..].to_vec();
            // Each trailing argument converts to the parameter's element type:
            // a float for `...float64`, an interface box for `...error`.
            let elem = param_tys.last().cloned();
            self.emit_lit_chunked(host::GSLICE_LIT, 0, 1, rest.len(), line, |c, i| {
                c.emit_arg(&rest[i], elem.as_ref())
            })?;
        }
        Ok(param_tys.len())
    }

    /// Compile a collected lambda to a `$lambda_N` subroutine. Slot 0 is the
    /// closure itself (captured values read via `GCLOSURE_GET`); parameters take
    /// slots `1..`.
    fn compile_lambda(&mut self, id: usize) -> Result<(), String> {
        let params = self.lambdas[id].params.clone();
        let body = self.lambdas[id].body.clone();
        let captures = self.lambdas[id].captures.clone();
        let cell_captures = self.lambdas[id].cell_captures.clone();
        let capture_types = self.lambdas[id].capture_types.clone();
        let results = self.lambdas[id].results.clone();
        let result_names = self.lambdas[id].result_names.clone();
        self.cur_tparams = self.lambdas[id].tparams.clone();
        self.cur_cores = self.lambdas[id].cores.clone();
        self.fn_results = results.clone();
        {
            let (ps, rn, b) = (
                self.lambdas[id].params.clone(),
                self.lambdas[id].result_names.clone(),
                self.lambdas[id].body.clone(),
            );
            let mut own = self.escape.non_escaping(&ps, &rn, &b, false);
            own.extend(self.lambdas[id].stack_slices.iter().cloned());
            self.stack_slices = own;
        }

        let entry = self.b.current_pos();
        let name_idx = self.b.add_name(&format!("$lambda_{id}"));
        self.b.add_sub_entry(name_idx, entry);

        let mut scope = Scope::new();
        self.types.clear();
        self.decl_types.clear();
        self.ptr_types.clear();
        self.seed_global_tys();
        // Same reason as in `compile_func`: a lambda body is compiled with a
        // fresh symbol table, so a closure name it inherited from whichever
        // function was compiled before it is not its own. A captured closure is
        // still called — through `active_captures` and `Op::CallDynamic`.
        self.closure_vars.clear();
        self.ptr_aliases.clear();
        // Re-seed the captured names with the types the enclosing scope had, so
        // a captured channel, `float32` or `uint64` keeps lowering by its type.
        for (name, ty) in captures.iter().zip(&capture_types) {
            if !ty.is_empty() {
                self.types.insert(name.clone(), numtype_of_ty(ty));
                self.decl_types.insert(name.clone(), ty.clone());
            }
        }
        for (name, ty) in captures.iter().zip(&self.lambdas[id].capture_ptr_types) {
            if let Some(ty) = ty {
                self.ptr_types.insert(name.clone(), ty.clone());
            }
        }
        let variadic = self.lambdas[id].variadic;
        let mut slot = 1u16; // slot 0 reserved for the closure ("self")
        for (n, p) in params.iter().enumerate() {
            scope.slots.insert(p.name.clone(), slot);
            // As on a declared function, the variadic parameter's written type
            // is its *element* type; inside the body the name is the slice.
            let ty = if variadic && n + 1 == params.len() {
                format!("[]{}", base_type(&p.ty))
            } else {
                base_type(&p.ty)
            };
            self.types.insert(p.name.clone(), numtype_of_ty(&ty));
            if p.ty.starts_with('*') {
                self.ptr_types.insert(p.name.clone(), p.ty.clone());
            }
            self.decl_types.insert(p.name.clone(), ty);
            slot += 1;
        }
        scope.next_slot = slot;
        self.active_captures = captures
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u16))
            .collect();
        // Captures that arrived as shared cells (captured by reference).
        self.active_cell_captures = captures
            .iter()
            .zip(&cell_captures)
            .filter(|(_, &cell)| cell)
            .map(|(n, _)| n.clone())
            .collect();
        // Named results are locals the body may read, assign and (through a
        // deferred closure) capture, so they join the capture analysis.
        self.named_results = if result_names.iter().any(|n| !n.is_empty()) {
            result_names.clone()
        } else {
            Vec::new()
        };
        let mut analysis_params = params.clone();
        for (name, ty) in result_names.iter().zip(&results) {
            if !name.is_empty() {
                analysis_params.push(Param {
                    name: name.clone(),
                    ty: ty.clone(),
                });
            }
        }
        // This lambda's own params/locals captured by a further-nested closure.
        let saved_boxed = std::mem::take(&mut self.boxed);
        self.boxed = boxed_vars(&analysis_params, &body);
        let addr_params: Vec<Param> = if variadic {
            analysis_params[..params.len().saturating_sub(1)].to_vec()
        } else {
            analysis_params.clone()
        };
        (self.addr_cells, self.addr_untyped) = self.addr_scalar_vars(&addr_params, &body);
        self.boxed.extend(self.addr_cells.iter().cloned());
        let addr_captures = self.lambdas[id].addr_captures.clone();
        self.addr_cells.extend(
            captures
                .iter()
                .zip(&addr_captures)
                .filter(|(_, &a)| a)
                .map(|(n, _)| n.clone()),
        );
        self.scope = Some(scope);

        // Prologue: bind the closure + params (closure deepest, at slot 0).
        for i in (0..slot).rev() {
            self.b.emit(Op::SetSlot(i), 0);
        }
        self.box_params(&params);

        self.bind_named_results(&results, &result_names, 0)?;

        self.fn_has_defer = body_has_defer(&body);
        let saved_panic_jumps = std::mem::take(&mut self.panic_jumps);
        if self.fn_has_defer {
            self.b.emit(Op::CallBuiltin(host::GDEFER_ENTER, 0), 0);
            self.emit_declare(DEFER_FRAME, 0);
        }

        for s in &body {
            self.stmt(s)?;
        }
        self.resolve_gotos()?;
        if self.named_results.is_empty() {
            self.b.emit(Op::LoadUndef, 0);
            self.emit_return(0);
        } else {
            self.emit_named_return(0);
        }
        self.emit_panic_epilogue(&results, 0);

        self.fn_results = Vec::new();
        self.named_results = Vec::new();
        self.panic_jumps = saved_panic_jumps;
        self.boxed = saved_boxed;
        self.addr_cells = HashSet::new();
        self.stack_slices = HashSet::new();
        self.fn_has_defer = false;
        self.scope = None;
        self.active_captures.clear();
        self.active_cell_captures.clear();
        Ok(())
    }

    /// Bind the named results to their zero values (boxed when captured). A
    /// generic function's type arguments must be bound first.
    fn bind_named_results(
        &mut self,
        results: &[String],
        names: &[String],
        line: u32,
    ) -> Result<(), String> {
        for (name, ty) in names.iter().zip(results) {
            if name.is_empty() {
                continue;
            }
            if self.structs.contains(ty) {
                self.struct_lit(ty, &[])?;
            } else {
                self.emit_zero(ty, line);
            }
            if ty.starts_with('*') {
                self.ptr_types.insert(name.clone(), ty.clone());
            }
            self.types.insert(name.clone(), numtype_of_ty(ty));
            self.decl_types.insert(name.clone(), base_type(ty));
            self.emit_declare(name, line);
        }
        Ok(())
    }

    /// After the prologue, wrap each boxed parameter's value in a fresh cell so a
    /// nested closure that captures the parameter shares its storage.
    fn box_params(&mut self, params: &[Param]) {
        for p in params {
            if self.boxed.contains(&p.name) {
                self.emit_get_raw(&p.name, 0);
                self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
                self.emit_set_raw(&p.name, 0);
            }
        }
    }

    /// The free variables of a lambda: names read in `body` that are neither its
    /// parameters/locals nor top-level functions, but are variables of the
    /// enclosing scope (captured by value).
    fn free_vars(&self, params: &[Param], body: &[Stmt]) -> Vec<String> {
        let mut bound: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
        let mut caps = Vec::new();
        for s in body {
            self.fv_stmt(s, &mut bound, &mut caps);
        }
        caps
    }

    /// True if `name` is a package-level variable (or a top-level `main`
    /// variable, which go-rs stores the same way) that no enclosing local or
    /// capture shadows.
    fn is_global_here(&self, name: &str) -> bool {
        self.globals.contains(name)
            && !self.scope_has(name)
            && !self.active_captures.contains_key(name)
    }

    /// True if `name` names a variable of the scope currently being compiled
    /// (a local/param/global, or a capture of an enclosing lambda).
    fn is_enclosing_var(&self, name: &str) -> bool {
        self.types.contains_key(name)
            || self.decl_types.contains_key(name)
            || self.active_captures.contains_key(name)
    }

    fn fv_stmt(&self, s: &Stmt, bound: &mut HashSet<String>, caps: &mut Vec<String>) {
        match s {
            Stmt::Var { name, init, .. } => {
                if let Some(e) = init {
                    self.fv_expr(e, bound, caps);
                }
                bound.insert(name.clone());
            }
            Stmt::Short { names, values, .. } => {
                for v in values {
                    self.fv_expr(v, bound, caps);
                }
                for n in names {
                    bound.insert(n.clone());
                }
            }
            Stmt::Assign { target, value, .. } => {
                self.fv_expr(target, bound, caps);
                self.fv_expr(value, bound, caps);
            }
            Stmt::AssignMulti {
                targets, values, ..
            } => {
                for e in targets.iter().chain(values) {
                    self.fv_expr(e, bound, caps);
                }
            }
            Stmt::IncDec { target, .. } => self.fv_expr(target, bound, caps),
            Stmt::ExprStmt(e) => self.fv_expr(e, bound, caps),
            Stmt::Return(vs, _) => {
                for e in vs {
                    self.fv_expr(e, bound, caps);
                }
            }
            Stmt::If {
                init,
                cond,
                then,
                els,
                ..
            } => {
                if let Some(i) = init {
                    self.fv_stmt(i, bound, caps);
                }
                self.fv_expr(cond, bound, caps);
                for s in then.iter().chain(els) {
                    self.fv_stmt(s, bound, caps);
                }
            }
            Stmt::For {
                init,
                cond,
                post,
                body,
                ..
            } => {
                if let Some(i) = init {
                    self.fv_stmt(i, bound, caps);
                }
                if let Some(c) = cond {
                    self.fv_expr(c, bound, caps);
                }
                if let Some(p) = post {
                    self.fv_stmt(p, bound, caps);
                }
                for s in body {
                    self.fv_stmt(s, bound, caps);
                }
            }
            Stmt::ForRange {
                key,
                val,
                iter,
                body,
                ..
            } => {
                self.fv_expr(iter, bound, caps);
                if let Some(k) = key {
                    bound.insert(k.clone());
                }
                if let Some(v) = val {
                    bound.insert(v.clone());
                }
                for s in body {
                    self.fv_stmt(s, bound, caps);
                }
            }
            Stmt::Go { call, .. } => self.fv_expr(call, bound, caps),
            Stmt::Defer { call, .. } => self.fv_expr(call, bound, caps),
            Stmt::Send { chan, val, .. } => {
                self.fv_expr(chan, bound, caps);
                self.fv_expr(val, bound, caps);
            }
            Stmt::Select { cases, default, .. } => {
                for c in cases {
                    match &c.comm {
                        SelectComm::Recv {
                            bind,
                            ok_bind,
                            chan,
                            ..
                        } => {
                            self.fv_expr(chan, bound, caps);
                            for v in [bind, ok_bind].into_iter().flatten() {
                                bound.insert(v.clone());
                            }
                        }
                        SelectComm::Send { chan, val } => {
                            self.fv_expr(chan, bound, caps);
                            self.fv_expr(val, bound, caps);
                        }
                    }
                    for s in &c.body {
                        self.fv_stmt(s, bound, caps);
                    }
                }
                if let Some(d) = default {
                    for s in d {
                        self.fv_stmt(s, bound, caps);
                    }
                }
            }
            Stmt::Switch {
                init,
                tag,
                cases,
                default,
                ..
            } => {
                if let Some(i) = init {
                    self.fv_stmt(i, bound, caps);
                }
                if let Some(t) = tag {
                    self.fv_expr(t, bound, caps);
                }
                for c in cases {
                    for e in &c.exprs {
                        self.fv_expr(e, bound, caps);
                    }
                    for s in &c.body {
                        self.fv_stmt(s, bound, caps);
                    }
                }
                if let Some(d) = default {
                    for s in d {
                        self.fv_stmt(s, bound, caps);
                    }
                }
            }
            Stmt::TypeSwitch {
                init,
                bind,
                expr,
                cases,
                default,
                ..
            } => {
                if let Some(i) = init {
                    self.fv_stmt(i, bound, caps);
                }
                self.fv_expr(expr, bound, caps);
                if let Some(b) = bind {
                    bound.insert(b.clone());
                }
                for c in cases {
                    for s in &c.body {
                        self.fv_stmt(s, bound, caps);
                    }
                }
                if let Some(d) = default {
                    for s in d {
                        self.fv_stmt(s, bound, caps);
                    }
                }
            }
            Stmt::Block(b) => {
                for s in b {
                    self.fv_stmt(s, bound, caps);
                }
            }
            Stmt::Break(..)
            | Stmt::Continue(..)
            | Stmt::Fallthrough(_)
            | Stmt::Goto(..)
            | Stmt::Label(..) => {}
        }
    }

    fn fv_expr(&self, e: &Expr, bound: &HashSet<String>, caps: &mut Vec<String>) {
        match e {
            // The name of a generic function, never a captured variable.
            Expr::Instantiate { .. } => {}
            Expr::Ident(n) => {
                if !bound.contains(n)
                    && self.is_enclosing_var(n)
                    && !(self.yield_reads_globals && self.is_global_here(n))
                    && !caps.contains(n)
                {
                    caps.push(n.clone());
                }
            }
            Expr::Unary { rhs, .. } => self.fv_expr(rhs, bound, caps),
            Expr::Binary { lhs, rhs, .. } => {
                self.fv_expr(lhs, bound, caps);
                self.fv_expr(rhs, bound, caps);
            }
            Expr::Call { func, args, .. } => {
                self.fv_expr(func, bound, caps);
                for a in args {
                    self.fv_expr(a, bound, caps);
                }
            }
            Expr::Selector { recv, .. } => self.fv_expr(recv, bound, caps),
            Expr::TypeAssert { expr, .. } => self.fv_expr(expr, bound, caps),
            Expr::Index { recv, index } => {
                self.fv_expr(recv, bound, caps);
                self.fv_expr(index, bound, caps);
            }
            Expr::Slice {
                recv,
                low,
                high,
                max,
            } => {
                self.fv_expr(recv, bound, caps);
                for e in [low, high, max].into_iter().flatten() {
                    self.fv_expr(e, bound, caps);
                }
            }
            Expr::SliceLit { elems, .. } => {
                for el in elems {
                    self.fv_expr(el, bound, caps);
                }
            }
            Expr::MapLit { pairs, .. } => {
                for (k, v) in pairs {
                    self.fv_expr(k, bound, caps);
                    self.fv_expr(v, bound, caps);
                }
            }
            Expr::StructLit { fields, .. } => {
                for (_, v) in fields {
                    self.fv_expr(v, bound, caps);
                }
            }
            Expr::Make { len, cap, .. } => {
                for b in [len, cap].into_iter().flatten() {
                    self.fv_expr(b, bound, caps);
                }
            }
            Expr::MakeChan { cap, .. } => {
                if let Some(c) = cap {
                    self.fv_expr(c, bound, caps);
                }
            }
            Expr::Recv { chan } => self.fv_expr(chan, bound, caps),
            // A nested function literal: its own params are bound; its remaining
            // free vars that name our scope become our captures too (chaining).
            Expr::FuncLit {
                params,
                result_names,
                body,
                ..
            } => {
                let mut inner = bound.clone();
                for p in params {
                    inner.insert(p.name.clone());
                }
                inner.extend(result_names.iter().cloned());
                for s in body {
                    self.fv_stmt(s, &mut inner, caps);
                }
            }
            Expr::Int(_) | Expr::Rune(_) | Expr::Float(..) | Expr::Str(_) | Expr::Bool(_) => {}
        }
    }

    // ── variable access ────────────────────────────────────────────────────

    /// Tell the `append` about to be called its element's size and whether the
    /// element holds pointers, which is what Go's allocator rounds the grown
    /// capacity by. Nothing is emitted when the element type is not known.
    fn emit_append_size(&mut self, base: Option<&Expr>, spread: bool, line: u32) {
        let Some(base) = base else { return };
        let container = self.underlying(&self.type_name(base));
        let Some(elem) = container
            .strip_prefix("[]")
            .map(str::to_string)
            .or_else(|| array_elem_ty(&container).map(str::to_string))
        else {
            return;
        };
        let Some((size, _, ptrs)) = self.type_layout(&elem, 0) else {
            return;
        };
        if size == 0 {
            return;
        }
        // An `append` to a variable that never leaves its frame grows from a
        // stack buffer when empty ([`crate::escape`]).
        // (a spread `append(s, t...)` always allocates).
        let root = match base {
            Expr::Slice { recv, .. } => recv,
            other => other,
        };
        let on_stack = !spread && matches!(root, Expr::Ident(n) if self.stack_slices.contains(n));
        self.b.emit(
            Op::LoadInt((size as i64) * 4 + i64::from(on_stack) * 2 + i64::from(ptrs)),
            line,
        );
        self.b.emit(Op::CallBuiltin(host::GAPPEND_SIZE, 1), line);
        self.b.emit(Op::Pop, line);
    }

    /// `(size, alignment, holds pointers)` of a written type on a 64-bit
    /// target, or `None` when it cannot be named. A struct is laid out in field
    /// order with Go's alignment, an array is `N` elements.
    fn type_layout(&self, ty: &str, depth: usize) -> Option<(usize, usize, bool)> {
        if depth > 8 {
            return None;
        }
        let ty = self.underlying(ty.trim());
        let t = ty.as_str();
        let scalar = |n: usize| Some((n, n, false));
        let pointer = Some((8, 8, true));
        match t {
            "int" | "uint" | "uintptr" | "int64" | "uint64" | "float64" => scalar(8),
            "int32" | "uint32" | "float32" | "rune" => scalar(4),
            "int16" | "uint16" => scalar(2),
            "int8" | "uint8" | "byte" | "bool" => scalar(1),
            "complex64" => Some((8, 4, false)),
            "complex128" => Some((16, 8, false)),
            "string" => Some((16, 8, true)),
            "error" | "any" | "interface{}" | "interface {}" => Some((16, 8, true)),
            _ if t.starts_with("[]") => Some((24, 8, true)),
            _ if t.starts_with('*')
                || t.starts_with("map[")
                || t.starts_with("chan ")
                || t.starts_with("func") =>
            {
                pointer
            }
            _ if self.iface_names.contains(t) => Some((16, 8, true)),
            _ if array_elem_ty(t).is_some() => {
                let n = array_len_of(t)?;
                let (size, align, ptrs) = self.type_layout(array_elem_ty(t)?, depth + 1)?;
                Some((size * n, align, ptrs && n > 0))
            }
            _ => {
                let fields = self.struct_fields.get(t)?;
                let (mut off, mut max_align, mut ptrs) = (0usize, 1usize, false);
                for (_, fty) in fields {
                    let (size, align, p) = self.type_layout(fty, depth + 1)?;
                    off = off.div_ceil(align) * align + size;
                    max_align = max_align.max(align);
                    ptrs |= p;
                }
                Some((off.div_ceil(max_align) * max_align, max_align, ptrs))
            }
        }
    }

    /// For a call to a generic function, pass its type arguments to the callee:
    /// the written ones, else those the arguments' static types fix. An
    /// argument of the enclosing generic function's own type parameter forwards
    /// that parameter's run-time binding.
    fn emit_targs(&mut self, name: &str, args: &[Expr], explicit: Option<&[String]>, line: u32) {
        let Some(bound) = self.bind_targs(name, args, explicit) else {
            return;
        };
        self.emit_targ_names(&bound, line);
        self.b
            .emit(Op::CallBuiltin(host::GSET_TARGS, bound.len() as u8), line);
        self.b.emit(Op::Pop, line);
    }

    /// Push each type argument's name: a type parameter of the enclosing
    /// generic function forwards its own run-time binding, and an argument
    /// nothing fixed is the empty name.
    fn emit_targ_names(&mut self, bound: &[Option<String>], line: u32) {
        for b in bound {
            match b {
                Some(t) if self.cur_tparams.contains(t) => {
                    self.emit_get(&format!("$T_{t}"), line);
                }
                t => {
                    let name = t.as_deref().map(canonical_ty).unwrap_or_default();
                    let c = self.b.add_constant(Value::str(name));
                    self.b.emit(Op::LoadConst(c), line);
                }
            }
        }
    }

    /// The type arguments of a call to the generic function `name`, aligned
    /// with its type parameters: the written ones, else those the arguments'
    /// static types fix. `None` when `name` is not generic.
    fn bind_targs(
        &self,
        name: &str,
        args: &[Expr],
        explicit: Option<&[String]>,
    ) -> Option<Vec<Option<String>>> {
        let g = self.generic_fns.get(name)?;
        let (tparams, param_tys, variadic) = (&g.tparams, &g.param_tys, g.variadic);
        let mut bound: Vec<Option<String>> = vec![None; tparams.len()];
        for (slot, ty) in bound.iter_mut().zip(explicit.unwrap_or_default()) {
            *slot = Some(ty.clone());
        }
        // Typed arguments first; an untyped constant only supplies a default
        // type to a parameter nothing else fixed.
        for pass in 0..2 {
            for (i, a) in args.iter().enumerate() {
                let pty = match param_tys.get(i) {
                    Some(t) => t.clone(),
                    None if variadic => param_tys.last().cloned().unwrap_or_default(),
                    None => continue,
                };
                let aty = match (pass, a) {
                    (
                        0,
                        Expr::Int(_)
                        | Expr::Rune(_)
                        | Expr::Float(..)
                        | Expr::Str(_)
                        | Expr::Bool(_),
                    ) => continue,
                    (1, Expr::Int(_)) => "int".to_string(),
                    (1, Expr::Rune(_)) => "int32".to_string(),
                    (1, Expr::Float(..)) => "float64".to_string(),
                    (1, Expr::Str(_)) => "string".to_string(),
                    (1, Expr::Bool(_)) => "bool".to_string(),
                    (1, _) => continue,
                    _ => self.static_ptr_ty(a).unwrap_or_else(|| self.type_name(a)),
                };
                if aty.is_empty() {
                    continue;
                }
                // `func(T) U` against a function value of a defined type.
                let aty = match pty.starts_with(|c: char| !c.is_alphanumeric())
                    || is_composite_ty(&pty)
                {
                    true => self.underlying(&aty),
                    false => aty,
                };
                unify_type(&pty, &aty, tparams, &mut bound);
            }
        }
        // `M ~map[K]V`: what `M` is fixes `K` and `V`.
        for (param, core) in &g.cores {
            let i = tparams.iter().position(|t| t == param);
            if let Some(m) = i.and_then(|i| bound[i].clone()) {
                unify_type(core, &self.underlying(&m), tparams, &mut bound);
            }
        }
        Some(bound)
    }

    /// The declared results `results` of the generic function `name`, with its
    /// type parameters replaced by what this call binds them to.
    fn instantiate_results(
        &self,
        name: &str,
        results: &[String],
        args: &[Expr],
        explicit: Option<&[String]>,
    ) -> Vec<String> {
        let (Some(bound), Some(g)) = (
            self.bind_targs(name, args, explicit),
            self.generic_fns.get(name),
        ) else {
            return results.to_vec();
        };
        results
            .iter()
            .map(|r| {
                map_type_words(r, |w| {
                    let i = g.tparams.iter().position(|t| t == w)?;
                    bound[i].clone()
                })
            })
            .collect()
    }

    /// Lower `&x` / `&s.f` / `&a[i]` when the operand is a scalar: the pointer
    /// is the variable's cell, or a reference to the field or element. Returns
    /// `false` (emitting nothing) for an operand that is not an addressable
    /// scalar, which takes the ordinary composite path.
    fn emit_scalar_addr(&mut self, operand: &Expr) -> Result<bool, String> {
        match operand {
            Expr::Ident(n) if self.is_addr_cell(n) => {
                self.emit_get_raw(n, 0);
                if self
                    .decl_types
                    .get(n)
                    .is_some_and(|t| self.cur_tparams.contains(t))
                {
                    self.b.emit(Op::CallBuiltin(host::GPTR_TO_VAR, 1), 0);
                }
                Ok(true)
            }
            Expr::Selector { recv, field }
                if self.is_scalar_ty(&self.field_ty(recv, field))
                    || self.is_ref_word_ty(&self.field_ty(recv, field)) =>
            {
                self.expr(recv)?;
                let c = self.b.add_constant(Value::str(field.clone()));
                self.b.emit(Op::LoadConst(c), 0);
                self.b.emit(Op::CallBuiltin(host::GADDR_FIELD, 2), 0);
                Ok(true)
            }
            Expr::Index { recv, index } => {
                let container = self.underlying(&self.type_name(recv));
                let elem = array_elem_ty(&container)
                    .or_else(|| container.strip_prefix("[]"))
                    .unwrap_or("");
                if elem.is_empty() || !(self.is_scalar_ty(elem) || self.is_ref_word_ty(elem)) {
                    return Ok(false);
                }
                self.expr(recv)?;
                self.expr(index)?;
                self.b.emit(Op::CallBuiltin(host::GADDR_ELEM, 2), 0);
                Ok(true)
            }
            // `new(int)`: a variable of its own, reachable only through the
            // pointer.
            Expr::Int(_) | Expr::Rune(_) | Expr::Float(..) | Expr::Str(_) | Expr::Bool(_) => {
                self.expr(operand)?;
                self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
                Ok(true)
            }
            // `new(pkg.T)`, which the parser writes as `&pkg.T{}` because it
            // cannot see the package's types: a `T` that is no struct is a
            // variable of its own, like `new(int)`, holding `T`'s zero.
            Expr::StructLit { type_name, fields }
                if fields.is_empty()
                    && type_name.contains('.')
                    && !self.struct_fields.contains_key(type_name) =>
            {
                let conv = Expr::Call {
                    func: Box::new(Expr::Ident(type_name.clone())),
                    args: vec![Expr::Int(0)],
                    spread: false,
                    line: 0,
                };
                if self.emit_scalar_addr(&conv)? {
                    return Ok(true);
                }
                self.emit_zero(type_name, 0);
                self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
                Ok(true)
            }
            // `new(Celsius)` of a defined scalar type, which the parser writes
            // as `&Celsius(0)`. (Go source cannot take `&` of a conversion.)
            Expr::Call { func, args, .. }
                if args.len() == 1
                    && matches!(func.as_ref(), Expr::Ident(t)
                        if self.is_scalar_defined_ptr(&format!("*{t}"))) =>
            {
                self.expr(operand)?;
                self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Whether `ty` is a scalar — a number, string or bool, or a defined type
    /// over one: a value `&x` can only address through the variable's own cell.
    fn is_scalar_ty(&self, ty: &str) -> bool {
        is_scalar_basic(&self.underlying(&base_type(ty)))
    }

    /// Whether a variable of type `ty` needs its own cell for `&x` to address
    /// it: a scalar ([`Self::is_scalar_ty`]) or an interface. An interface
    /// value is `nil` or the handle of its dynamic value, so a pointer to the
    /// variable cannot be that handle — `*errp = err` through `&err` must
    /// rebind the variable, not overwrite the error it held.
    ///
    /// A variable of a type parameter's type has one too, as it may be any of
    /// these at run time.
    fn is_addr_cell_ty(&self, ty: &str) -> bool {
        self.is_scalar_ty(ty) || self.is_ref_word_ty(ty) || self.cur_tparams.iter().any(|t| t == ty)
    }

    /// Whether a variable of type `ty` holds one handle that assignment
    /// replaces — a pointer, an interface, a func or a channel. A pointer to
    /// such a variable (`**T`, `*error`, `*func()`) addresses the variable, not
    /// the object its current handle names.
    fn is_ref_word_ty(&self, ty: &str) -> bool {
        if ty.starts_with('*') || self.is_iface_ty(ty) {
            return true;
        }
        let under = self.underlying(ty);
        under.starts_with("func")
            || under.starts_with("chan ")
            || under.starts_with("[]")
            || under.starts_with("map[")
    }

    /// The names of `params` and of the locals declared in `body` (not inside
    /// nested literals) whose declared or evident type is a scalar. An
    /// initializer that is not a literal, a conversion, `len`/`cap` or
    /// arithmetic over known scalars leaves the variable out: it is not boxed,
    /// as before.
    fn scalar_decls(&self, params: &[Param], body: &[Stmt]) -> HashSet<String> {
        fn visit<'a>(s: &'a Stmt, out: &mut Vec<&'a Stmt>) {
            let all = |b: &'a [Stmt], out: &mut Vec<&'a Stmt>| {
                for s in b {
                    visit(s, out);
                }
            };
            match s {
                Stmt::Var { .. } | Stmt::Short { .. } => out.push(s),
                Stmt::If {
                    init, then, els, ..
                } => {
                    if let Some(i) = init {
                        visit(i, out);
                    }
                    all(then, out);
                    all(els, out);
                }
                Stmt::For {
                    init, post, body, ..
                } => {
                    for i in [init, post].into_iter().flatten() {
                        visit(i, out);
                    }
                    all(body, out);
                }
                Stmt::ForRange { body, .. } | Stmt::Block(body) => all(body, out),
                Stmt::Switch {
                    init,
                    cases,
                    default,
                    ..
                } => {
                    if let Some(i) = init {
                        visit(i, out);
                    }
                    for c in cases {
                        all(&c.body, out);
                    }
                    if let Some(d) = default {
                        all(d, out);
                    }
                }
                Stmt::TypeSwitch {
                    init,
                    cases,
                    default,
                    ..
                } => {
                    if let Some(i) = init {
                        visit(i, out);
                    }
                    for c in cases {
                        all(&c.body, out);
                    }
                    if let Some(d) = default {
                        all(d, out);
                    }
                }
                Stmt::Select { cases, default, .. } => {
                    for c in cases {
                        all(&c.body, out);
                    }
                    if let Some(d) = default {
                        all(d, out);
                    }
                }
                _ => {}
            }
        }
        let mut out: HashSet<String> = params
            .iter()
            .filter(|p| self.is_addr_cell_ty(&p.ty))
            .map(|p| p.name.clone())
            .collect();
        let mut decls: Vec<&Stmt> = Vec::new();
        for s in body {
            visit(s, &mut decls);
        }
        // Two passes, so `v := i * 2` is a scalar once `i` is known to be.
        for _ in 0..2 {
            for s in &decls {
                match s {
                    Stmt::Var {
                        name, ty: Some(t), ..
                    } if self.is_addr_cell_ty(t) => {
                        out.insert(name.clone());
                    }
                    Stmt::Var {
                        name,
                        ty: None,
                        init: Some(e),
                        ..
                    } if self.evident_scalar(e, &out) => {
                        out.insert(name.clone());
                    }
                    // `n, err := strconv.Atoi(s)` / `a, b := two()`: the
                    // callee's declared results type each name.
                    Stmt::Short { names, values, .. }
                        if values.len() == 1 && matches!(values[0], Expr::Call { .. }) =>
                    {
                        let results = self.call_result_types(&values[0]);
                        if results.len() == names.len() {
                            for (n, t) in names.iter().zip(&results) {
                                if self.is_addr_cell_ty(t) {
                                    out.insert(n.clone());
                                }
                            }
                        } else if self.evident_scalar(&values[0], &out) {
                            out.extend(names.iter().cloned());
                        }
                    }
                    Stmt::Short { names, values, .. } if names.len() == values.len() => {
                        for (n, v) in names.iter().zip(values) {
                            if self.evident_scalar(v, &out) {
                                out.insert(n.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// Whether an initializer is evidently a scalar without type inference: a
    /// literal, a conversion to a scalar type, `len`/`cap`, a name already
    /// known to be a scalar, or arithmetic over those.
    fn evident_scalar(&self, e: &Expr, known: &HashSet<String>) -> bool {
        match e {
            Expr::Int(_) | Expr::Rune(_) | Expr::Float(..) | Expr::Str(_) | Expr::Bool(_) => true,
            // `p := &T{}` / `f := func() {}`: one handle, as a scalar is one
            // word ([`Self::is_ref_word_ty`]).
            Expr::Unary { op: UnOp::Addr, .. } | Expr::FuncLit { .. } => true,
            Expr::Ident(n) => known.contains(n),
            Expr::Unary {
                op: UnOp::Neg | UnOp::Not | UnOp::BitNot,
                rhs,
            } => self.evident_scalar(rhs, known),
            Expr::Binary { lhs, rhs, .. } => {
                self.evident_scalar(lhs, known) && self.evident_scalar(rhs, known)
            }
            Expr::Call { func, args, .. } => match &**func {
                Expr::Ident(n) if n == "len" || n == "cap" => args.len() == 1,
                Expr::Ident(n) => args.len() == 1 && self.is_scalar_ty(n),
                _ => false,
            },
            _ => false,
        }
    }

    /// The scalar locals of a function whose address is taken: each lives in a
    /// cell, which is the pointer `&x` hands out. A loop variable is given a
    /// fresh cell per iteration, as Go 1.22 gives it a fresh variable.
    ///
    /// The second set holds the members whose declaration does not say what
    /// they are; see [`Self::addr_untyped`].
    fn addr_scalar_vars(
        &self,
        params: &[Param],
        body: &[Stmt],
    ) -> (HashSet<String>, HashSet<String>) {
        let mut taken = addr_taken_names(body);
        if taken.is_empty() {
            return (HashSet::new(), HashSet::new());
        }
        let decls = self.scalar_decls(params, body);
        let mut untyped = HashSet::new();
        for s in body {
            collect_untyped_locals(s, &mut untyped);
        }
        untyped.retain(|n| taken.contains(n) && !decls.contains(n));
        taken.retain(|n| decls.contains(n) || untyped.contains(n));
        (taken, untyped)
    }

    /// Whether `&name` is the variable's own cell: a scalar local or global
    /// whose address the program takes.
    fn is_addr_cell(&self, name: &str) -> bool {
        (self.addr_cells.contains(name)
            && self.is_boxed(name)
            && (!self.addr_untyped.contains(name) || self.declared_cell_ty(name)))
            || (self.global_addr_cells.contains(name) && self.is_global_here(name))
    }

    /// Whether the type recorded at `name`'s declaration is one a cell
    /// addresses ([`Self::is_addr_cell_ty`]).
    fn declared_cell_ty(&self, name: &str) -> bool {
        if self.ptr_types.get(name).is_some_and(|t| t.starts_with('*')) {
            return true;
        }
        match self.decl_types.get(name) {
            Some(t) if !t.is_empty() => self.is_addr_cell_ty(t),
            _ => self.types.get(name).is_some_and(|t| *t != NumType::Unknown),
        }
    }

    /// Whether `name` is captured by reference in the current function — a boxed
    /// local, or a cell capture inside a lambda (both live in a shared cell).
    fn is_boxed(&self, name: &str) -> bool {
        self.boxed.contains(name)
            || self.active_cell_captures.contains(name)
            || (self.global_cells.contains(name) && self.is_global_here(name))
    }

    /// Push a variable's raw storage: the closure cell handle for a captured or
    /// boxed variable, otherwise its plain value. Callers deref (`GCELL_GET`)
    /// when they want the boxed value.
    fn emit_get_raw(&mut self, name: &str, line: u32) {
        // Inside a lambda, a captured variable is read from the closure (slot 0).
        if let Some(&idx) = self.active_captures.get(name) {
            self.b.emit(Op::GetSlot(0), line);
            self.b.emit(Op::LoadInt(idx as i64), line);
            self.b.emit(Op::CallBuiltin(host::GCLOSURE_GET, 2), line);
            return;
        }
        // Inside a function, a name that is not a local slot but is a package
        // global is read as a name-indexed global (`GetVar`), not an empty slot.
        if self.scope.is_some() && !self.scope_has(name) && self.globals.contains(name) {
            let idx = self.b.add_name(name);
            self.b.emit(Op::GetVar(idx), line);
            return;
        }
        match &mut self.scope {
            Some(scope) => {
                let slot = scope.slot(name);
                self.b.emit(Op::GetSlot(slot), line);
            }
            None => {
                let idx = self.b.add_name(name);
                self.b.emit(Op::GetVar(idx), line);
            }
        }
    }

    /// Whether `name` is already a slot in the current function's scope.
    fn scope_has(&self, name: &str) -> bool {
        self.scope.as_ref().is_some_and(|s| s.has(name))
    }

    /// Whether `name` on the left of `:=` is an existing variable of the current
    /// function, which Go assigns to rather than declares.
    fn redeclares(&self, name: &str) -> bool {
        self.scope.is_none() || self.scope_has(name)
    }

    /// `pkg.Func` naming a natively implemented stdlib function in a value
    /// position: the function literal that stands for it
    /// ([`crate::pkg::stdlib_func_value`]). `None` for anything else, including
    /// a selector on a variable that happens to share a package's name.
    fn stdlib_func_lit(&self, e: &Expr) -> Option<Expr> {
        let Expr::Selector { recv, field } = e else {
            return None;
        };
        let Expr::Ident(pkg) = recv.as_ref() else {
            return None;
        };
        if self.scope_has(pkg) || self.globals.contains(pkg) || self.decl_types.contains_key(pkg) {
            return None;
        }
        crate::pkg::stdlib_func_value(pkg, field)
    }

    /// Store the top of stack into a variable's raw storage (slot/global).
    fn emit_set_raw(&mut self, name: &str, line: u32) {
        // Assigning to a package global from inside a function writes the global
        // (`SetVar`), not a fresh local slot. A shadowing local declaration
        // pre-registers its slot in `emit_declare`, so `scope_has` is true there.
        if self.scope.is_some() && !self.scope_has(name) && self.globals.contains(name) {
            let idx = self.b.add_name(name);
            self.b.emit(Op::SetVar(idx), line);
            return;
        }
        match &mut self.scope {
            Some(scope) => {
                let slot = scope.slot(name);
                self.b.emit(Op::SetSlot(slot), line);
            }
            None => {
                let idx = self.b.add_name(name);
                self.b.emit(Op::SetVar(idx), line);
            }
        }
    }

    fn emit_get(&mut self, name: &str, line: u32) {
        self.emit_get_raw(name, line);
        if self.is_boxed(name) {
            // The raw value is the cell handle; dereference to the boxed value.
            self.b.emit(Op::CallBuiltin(host::GCELL_GET, 1), line);
        }
    }

    fn emit_set(&mut self, name: &str, line: u32) {
        if self.is_boxed(name) {
            // Store into the shared cell: stack is `[value]`, push the cell handle
            // above it, then `GCELL_SET` writes through (visible to every closure).
            self.emit_get_raw(name, line);
            self.b.emit(Op::CallBuiltin(host::GCELL_SET, 2), line);
            // A builtin's result is always pushed; a store leaves nothing.
            self.b.emit(Op::Pop, line);
        } else {
            self.emit_set_raw(name, line);
        }
    }

    /// Declare a variable, binding the value on the stack. A boxed variable is
    /// wrapped in a fresh cell so its closures share the storage.
    fn emit_declare(&mut self, name: &str, line: u32) {
        // Pre-register the local slot so a declaration that shadows a package
        // global binds a fresh local (rather than writing the global): after
        // this, `scope_has(name)` is true, so `emit_set_raw` uses the slot.
        if let Some(scope) = self.scope.as_mut() {
            scope.slot(name);
        }
        if self.boxed.contains(name) {
            self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), line);
            self.emit_set_raw(name, line);
        } else {
            self.emit_set(name, line);
        }
    }

    // ── statements ─────────────────────────────────────────────────────────

    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        // In debug mode, emit a line marker before the statement so `--dap` can
        // stop on it. `CallBuiltin` always pushes its return value, so pop it.
        let line = stmt_line(s);
        if self.debug && line != 0 {
            self.b.emit(Op::CallBuiltin(crate::host::DBG_LINE, 0), line);
            self.b.emit(Op::Pop, line);
        }
        self.check_const_decl(s)?;
        self.track_ptr_alias(s);
        match s {
            Stmt::Var {
                name,
                ty,
                init,
                line,
            } => {
                let nt = match (ty, init) {
                    (Some(t), _) => numtype_of_ty(&self.underlying(&base_type(t))),
                    (None, Some(e)) => self.infer(e),
                    (None, None) => NumType::Unknown,
                };
                let decl_ty = match (ty, init) {
                    (Some(t), _) => base_type(t),
                    (None, Some(e)) => self.type_name(e),
                    (None, None) => String::new(),
                };
                if let Some(k) = map_key_ty(&decl_ty) {
                    self.check_map_key(k, *line)?;
                }
                // `var s T` where T is a *value* struct type → its zero value is a
                // struct with every field zeroed (so `s.f` and methods work). A
                // pointer `var p *T` is nil, not a zero struct.
                let is_pointer = ty.as_ref().is_some_and(|t| t.starts_with('*'));
                if let (true, Some(t)) = (is_pointer, ty) {
                    self.ptr_types.insert(name.clone(), t.clone());
                } else if let (None, Some(t)) =
                    (ty, init.as_ref().and_then(|e| self.static_ptr_ty(e)))
                {
                    self.ptr_types.insert(name.clone(), t);
                }
                match init {
                    // `var x float64 = 3` stores a float, not the raw integer
                    // constant — Go converts on assignment to a declared type.
                    Some(e)
                        if (nt == NumType::Float && self.infer(e) == NumType::Int)
                            || decl_ty == "float32" =>
                    {
                        let t = ty.clone().unwrap_or_default();
                        self.closure_vars.remove(name);
                        self.emit_typed(e, &t)?;
                    }
                    // `var s []int = nil` — the written type makes the `nil` a
                    // typed one, so it prints `[]` like the initializer-less form.
                    Some(e) if self.is_nil_literal(e) => {
                        let t = ty.clone().unwrap_or_default();
                        self.closure_vars.remove(name);
                        self.emit_zero(&t, *line);
                    }
                    // `var s Shower = Celsius(3)` converts to the interface.
                    // (The box is idempotent, so a name `emit_rhs` already
                    // knows as interface-typed is not wrapped twice.)
                    Some(e) if ty.as_ref().is_some_and(|t| self.is_iface_ty(t)) => {
                        self.emit_rhs(name, e, false)?;
                        self.emit_iface_box(e, *line);
                    }
                    Some(e) => self.emit_rhs(name, e, false)?,
                    None if !is_pointer && self.structs.contains(&decl_ty) => {
                        self.struct_lit(&decl_ty, &[])?
                    }
                    // `var s []int` / `var m map[string]int` — the written type
                    // chooses the typed nil; without one there is nothing to type.
                    None => match ty {
                        Some(t) => self.emit_zero(t, *line),
                        None => self.emit_default(nt, *line),
                    },
                }
                // `var a [N]T` is an array slot however it was initialized, so
                // it stamps the written type for `%T`/`%#v`. The form without an
                // initializer lowers to a `make`, which carries no type of its
                // own; the other forms re-stamp the type they already have.
                if let Some(t) = ty.as_deref().filter(|t| array_elem_ty(t).is_some()) {
                    let t = t.to_string();
                    self.emit_array_tag(&t, *line);
                }
                self.types.insert(name.clone(), nt);
                self.decl_types.insert(name.clone(), decl_ty);
                match ty.as_deref() {
                    Some(t) if t.starts_with('*') && self.structs.contains(&base_type(t)) => {
                        self.ptr_struct_vars.insert(name.clone());
                    }
                    _ => {
                        self.ptr_struct_vars.remove(name);
                    }
                }
                self.emit_declare(name, *line);
            }
            Stmt::Short {
                names,
                values,
                line,
            } => {
                // A name bound to `&x` or to a call whose result is a pointer
                // holds a pointer: returning or passing it must not copy.
                for (n, v) in names.iter().zip(values) {
                    match self.static_ptr_ty(v) {
                        Some(t) => {
                            self.ptr_types.insert(n.clone(), t);
                        }
                        None => {
                            self.ptr_types.remove(n);
                        }
                    }
                }
                // `v, ok := x.(T)` / `<-ch` / `m[k]` — the three comma-ok forms,
                // lowered to a pair of temporaries and declared from them.
                if names.len() == 2 && values.len() == 1 {
                    if let Some(co) = self.comma_ok(&values[0], *line)? {
                        self.emit_get(&co.value, *line);
                        self.types.insert(names[0].clone(), co.value_num_ty);
                        self.decl_types
                            .insert(names[0].clone(), co.value_decl_ty.clone());
                        self.emit_declare(&names[0], *line);
                        self.emit_get(&co.ok, *line);
                        self.types.insert(names[1].clone(), NumType::Bool);
                        self.emit_declare(&names[1], *line);
                        return Ok(());
                    }
                }
                // `a, b := f()` where a user `func` returns exactly len(names)
                // values: destructure the returned tuple (a slice heap value).
                if names.len() >= 2
                    && values.len() == 1
                    && self.call_result_count(&values[0]) == Some(names.len())
                {
                    let n = self.temp_counter;
                    self.temp_counter += 1;
                    let tup = format!("$tup{n}");
                    self.expr(&values[0])?;
                    self.emit_set(&tup, *line);
                    let result_tys = self.call_result_types(&values[0]);
                    for (i, name) in names.iter().enumerate() {
                        self.emit_get(&tup, *line);
                        self.b.emit(Op::LoadInt(i as i64), *line);
                        self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), *line);
                        // Each name takes its result's declared type: a
                        // `uint64` still prints unsigned, and a function-typed
                        // result keeps the signature a call through the name
                        // packs and destructures by (`next, stop :=
                        // iter.Pull(seq)`).
                        // A pointer result is recorded by its pointee, as a
                        // `var p *T` is, so `h.rs` finds `H`'s field.
                        let ty = result_tys.get(i).cloned().unwrap_or_default();
                        self.types.insert(name.clone(), numtype_of_ty(&ty));
                        if ty.starts_with('*') {
                            self.ptr_types.insert(name.clone(), ty.clone());
                        }
                        self.decl_types.insert(name.clone(), base_type(&ty));
                        self.emit_declare(name, *line);
                    }
                }
                // `n, _ := strconv.Atoi(s)` — a single-value call (in go-rs) with
                // extra names: bind the first, pad the rest with nil (the common
                // comma-ok / (v, err) idiom over a builtin-backed call).
                else if names.len() > values.len()
                    && values.len() == 1
                    && matches!(&values[0], Expr::Call { .. })
                {
                    let e = &values[0];
                    let nt = self.infer(e);
                    let dt = self.type_name(e);
                    self.emit_rhs(&names[0], e, self.redeclares(&names[0]))?;
                    self.types.insert(names[0].clone(), nt);
                    self.decl_types.insert(names[0].clone(), dt);
                    self.emit_declare(&names[0], *line);
                    for name in &names[1..] {
                        self.b.emit(Op::LoadUndef, *line);
                        self.types.insert(name.clone(), NumType::Unknown);
                        self.emit_declare(name, *line);
                    }
                } else if names.len() != values.len() {
                    return Err(format!(
                        "go-rs: assignment mismatch: {} variables but {} values (line {line})",
                        names.len(),
                        values.len()
                    ));
                } else {
                    for (name, e) in names.iter().zip(values) {
                        // `n := strconv.Atoi(s)` — Go rejects binding a two-value
                        // call to one name.
                        self.check_single_value(e, *line)?;
                        let nt = self.infer(e);
                        let dt = match self.type_name(e) {
                            // `n := 0` declares the constant's default type.
                            t if t.is_empty() => {
                                untyped_const_default(e).unwrap_or_default().to_string()
                            }
                            t => t,
                        };
                        self.emit_rhs(name, e, self.redeclares(name))?;
                        self.types.insert(name.clone(), nt);
                        self.decl_types.insert(name.clone(), dt);
                        self.emit_declare(name, *line);
                    }
                }
            }
            Stmt::Assign {
                target,
                op,
                value,
                line,
            } => {
                self.assign(target, *op, value, *line)?;
                // `*p = v` with `p := &s`: `s` is reloaded through `p`.
                if let Expr::Unary {
                    op: UnOp::Deref,
                    rhs,
                } = target
                {
                    if let Expr::Ident(p) = rhs.as_ref() {
                        if let Some(var) = self.ptr_aliases.get(p).cloned() {
                            self.emit_reload(&var, p, *line)?;
                        }
                    }
                }
            }
            Stmt::AssignMulti {
                targets,
                values,
                line,
            } => self.assign_multi(targets, values, *line)?,
            Stmt::IncDec { target, inc, line } => {
                let one = Expr::Int(1);
                let op = if *inc { AssignOp::Add } else { AssignOp::Sub };
                self.assign(target, op, &one, *line)?;
            }
            Stmt::ExprStmt(e) => {
                // Armed only when the statement's OWN top-level call is a print,
                // never when one merely appears somewhere inside it: in
                // `sink(fmt.Println(x))` the print's result IS read, so it must
                // still build its pair.
                self.discard_print = is_fmt_print_call(e);
                self.expr(e)?;
                self.discard_print = false;
                // Every expression leaves exactly one value; a bare expression
                // statement discards it.
                self.b.emit(Op::Pop, 0);
            }
            Stmt::Return(vals, line)
                if self.scope.is_some()
                    && vals.len() == 1
                    && self.fn_results.len() >= 2
                    && self.call_result_count(&vals[0]) == Some(self.fn_results.len())
                    && self.forward_converts(&vals[0], &self.fn_results) =>
            {
                let spilled = self.spill_tuple(&vals[0], self.fn_results.len(), *line)?;
                self.stmt(&Stmt::Return(spilled, *line))?;
            }
            Stmt::Return(vals, line) => match self.scope {
                // A named-result function: `return e…` assigns the named results
                // (Go allows explicit values even with named results), a bare
                // `return` keeps their current values; either way deferred calls
                // run, then the named results are returned.
                Some(_) if !self.named_results.is_empty() => {
                    if !vals.is_empty() {
                        let names = self.named_results.clone();
                        let tys = self.fn_results.clone();
                        // `return f()` forwarding a call that yields exactly as
                        // many values as there are results — Go assigns them
                        // position by position. Zipping the names against the
                        // one written value instead puts the callee's whole
                        // tuple in the first name and leaves the rest at their
                        // zero, which is what made `io.WriteString` answer
                        // `[2 <nil>] <nil>`.
                        if vals.len() == 1
                            && names.len() >= 2
                            && self.call_result_count(&vals[0]) == Some(names.len())
                        {
                            let n = self.temp_counter;
                            self.temp_counter += 1;
                            let tup = format!("$rt{n}");
                            self.expr(&vals[0])?;
                            self.types.insert(tup.clone(), NumType::Unknown);
                            self.emit_set(&tup, *line);
                            for (i, name) in names.iter().enumerate() {
                                self.emit_get(&tup, *line);
                                self.b.emit(Op::LoadInt(i as i64), *line);
                                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), *line);
                                self.emit_set(name, *line);
                            }
                        } else {
                            for (i, (name, e)) in names.iter().zip(vals).enumerate() {
                                self.emit_result(e, i, &tys)?;
                                self.emit_set(name, *line);
                            }
                        }
                    }
                    self.emit_named_return(*line);
                }
                Some(_) => {
                    match vals.len() {
                        0 => {
                            self.b.emit(Op::LoadUndef, *line);
                        }
                        1 => {
                            let tys = self.fn_results.clone();
                            self.emit_result(&vals[0], 0, &tys)?
                        }
                        // Multiple results are returned as one tuple (a slice
                        // heap value), destructured at the call site.
                        n => {
                            let tys = self.fn_results.clone();
                            let vals = vals.clone();
                            self.emit_lit_chunked(host::GSLICE_LIT, 0, 1, n, *line, |c, i| {
                                c.emit_result(&vals[i], i, &tys)
                            })?;
                        }
                    }
                    self.emit_return(*line);
                }
                None => {
                    // `return` in `main` — evaluate for effect, then jump to end.
                    for e in vals {
                        self.expr(e)?;
                        self.b.emit(Op::Pop, *line);
                    }
                    let j = self.b.emit(Op::Jump(0), *line);
                    self.main_exits.push(j);
                }
            },
            Stmt::If {
                init,
                cond,
                then,
                els,
                ..
            } => {
                if let Some(init) = init {
                    self.stmt(init)?;
                }
                self.expr(cond)?;
                let jf = self.b.emit(Op::JumpIfFalse(0), 0);
                for s in then {
                    self.stmt(s)?;
                }
                if els.is_empty() {
                    let end = self.b.current_pos();
                    self.b.patch_jump(jf, end);
                } else {
                    let jmp = self.b.emit(Op::Jump(0), 0);
                    let else_start = self.b.current_pos();
                    self.b.patch_jump(jf, else_start);
                    for s in els {
                        self.stmt(s)?;
                    }
                    let end = self.b.current_pos();
                    self.b.patch_jump(jmp, end);
                }
            }
            Stmt::For {
                init,
                cond,
                post,
                body,
                label,
                ..
            } => self.compile_for(init, cond, post, body, label)?,
            // A Go 1.23 iterator function is called with the body as its
            // `yield`, not walked.
            Stmt::ForRange {
                key,
                val,
                define,
                iter,
                body,
                label,
                ..
            } if self.is_func_iterator(iter) => {
                self.compile_for_range_func(key, val, *define, iter, body, label)?
            }
            Stmt::ForRange {
                key,
                val,
                define,
                iter,
                body,
                label,
                ..
            } => self.compile_for_range(key, val, *define, iter, body, label)?,
            Stmt::Go { call, line } => {
                let Expr::Call {
                    func, args, spread, ..
                } = call
                else {
                    return Err(format!(
                        "go-rs: `go` requires a function call (line {line})"
                    ));
                };
                match func.as_ref() {
                    // `go f(args)` — a top-level function. A generic one takes
                    // its type arguments at the call, so it is called by the
                    // snapshot closure below.
                    Expr::Ident(name)
                        if self.funcs.contains_key(name)
                            && !self.generic_fns.contains_key(name) =>
                    {
                        let sig = &self.funcs[name];
                        let (ptys, var) = (sig.param_tys.clone(), sig.variadic);
                        let argc =
                            self.emit_call_operands(&ptys, var, args, *spread, name, *line)?;
                        let idx = self.b.add_name(name);
                        self.b.emit(Op::Go(idx, argc as u8), *line);
                    }
                    // `go f(args)` where `f` is a closure variable.
                    Expr::Ident(name) if self.closure_vars.contains_key(name) => {
                        let id = self.closure_vars[name];
                        self.emit_get(name, *line);
                        let (ptys, var) = self.lambda_sig(id);
                        let argc =
                            self.emit_call_operands(&ptys, var, args, *spread, name, *line)?;
                        let idx = self.b.add_name(&format!("$lambda_{id}"));
                        self.b.emit(Op::Go(idx, argc as u8 + 1), *line);
                    }
                    // `go func(){ … }(args)` — an immediately-invoked closure.
                    Expr::FuncLit {
                        params,
                        body,
                        variadic,
                        results,
                        result_names,
                    } => {
                        let id = self.emit_funclit(params, body, *variadic, results, result_names);
                        let (ptys, var) = self.lambda_sig(id);
                        let argc =
                            self.emit_call_operands(&ptys, var, args, *spread, "closure", *line)?;
                        let idx = self.b.add_name(&format!("$lambda_{id}"));
                        self.b.emit(Op::Go(idx, argc as u8 + 1), *line);
                    }
                    // Any other callee — a method call, a captured or field func
                    // value, an indexed one, a package function: snapshot the
                    // callee and arguments into a closure, as `defer` does, and
                    // run that closure as the goroutine.
                    _ => {
                        let id = self.emit_snapshot_call(call, "go", *line)?;
                        let idx = self.b.add_name(&format!("$lambda_{id}"));
                        self.b.emit(Op::Go(idx, 1), *line);
                    }
                }
            }
            // `fallthrough` is realized structurally by `compile_switch` (it
            // detects a case body ending in one); here it emits nothing.
            Stmt::Fallthrough(_) => {}
            Stmt::Label(name, line) => {
                let pos = self.b.current_pos();
                if self.labels.insert(name.clone(), (pos, *line)).is_some() {
                    return Err(format!(
                        "go-rs: label `{name}` already defined (line {line})"
                    ));
                }
            }
            Stmt::Goto(name, line) => {
                let j = self.b.emit(Op::Jump(0), *line);
                self.gotos.push((name.clone(), j, *line));
            }
            Stmt::Defer { call, line } => self.compile_defer(call, *line)?,
            Stmt::Send { chan, val, line } => {
                self.expr(chan)?;
                // Sending on a closed channel is a recoverable panic; the
                // scheduler would end the run, so the frontend's closed set is
                // checked before the value is sent.
                self.b
                    .emit(Op::CallBuiltin(host::GCHAN_SEND_CHECK, 1), *line);
                self.emit_panic_check(*line);
                // A send transfers a *copy* of a struct value: the sender may go
                // on mutating its own variable without the receiver seeing it.
                // It also converts an untyped constant to the element type, so
                // `ch <- 1` on a `chan float64` sends a float.
                let elem = self.chan_elem_ty(chan);
                self.emit_typed(val, &elem)?;
                self.b.emit(Op::ChanSend, *line);
            }
            Stmt::Select {
                cases,
                default,
                line,
            } => self.compile_select(cases, default, *line)?,
            Stmt::Switch {
                init,
                tag,
                cases,
                default,
                line,
                label,
            } => self.compile_switch(init, tag, cases, default, *line, label)?,
            Stmt::TypeSwitch {
                init,
                bind,
                expr,
                cases,
                default,
                line,
            } => self.compile_type_switch(init, bind, expr, cases, default, *line)?,
            Stmt::Break(line, label) => {
                let j = self.b.emit(Op::Jump(0), *line);
                // A labeled `break` leaves the loop or `switch` carrying that
                // label, however many scopes out it is; an unlabeled one leaves
                // the innermost.
                let scope = match label {
                    Some(l) => self
                        .loops
                        .iter_mut()
                        .rev()
                        .find(|s| s.label.as_deref() == Some(l.as_str()))
                        .ok_or_else(|| {
                            format!("go-rs: no enclosing label `{l}` for `break` (line {line})")
                        })?,
                    None => self
                        .loops
                        .last_mut()
                        .ok_or_else(|| format!("go-rs: `break` outside a loop (line {line})"))?,
                };
                scope.breaks.push(j);
                self.branch_labels.extend(label.iter().cloned());
            }
            Stmt::Continue(line, label) => {
                let j = self.b.emit(Op::Jump(0), *line);
                // `continue` targets a *loop*, so a `switch` scope is skipped
                // whether or not it carries the named label — Go only allows the
                // label of an enclosing loop here.
                let scope = match label {
                    Some(l) => self
                        .loops
                        .iter_mut()
                        .rev()
                        .find(|s| !s.is_switch && s.label.as_deref() == Some(l.as_str()))
                        .ok_or_else(|| {
                            format!("go-rs: no enclosing loop labeled `{l}` for `continue` (line {line})")
                        })?,
                    None => self
                        .loops
                        .iter_mut()
                        .rev()
                        .find(|s| !s.is_switch)
                        .ok_or_else(|| format!("go-rs: `continue` outside a loop (line {line})"))?,
                };
                scope.continues.push(j);
                self.branch_labels.extend(label.iter().cloned());
            }
            Stmt::Block(stmts) => {
                for s in stmts {
                    self.stmt(s)?;
                }
            }
        }
        Ok(())
    }

    /// Lower `for init; cond; post { … }` — which is also Go's `while` (`for
    /// cond {}`) and its infinite loop (`for {}`) — **rotated**: the condition
    /// is emitted once above the body as an entry guard and once below it as a
    /// *conditional backward branch*, instead of once at the top closed by an
    /// unconditional `Jump` back to it.
    ///
    /// The shape is what fusevm's tracing JIT requires: it only closes a
    /// recorded trace on a conditional backward branch. Emitted the other way
    /// `go --tiers` reported `trace-eligible=true traced=false` and `reaches
    /// native code false` for every counted loop go-rs produced, so the hottest
    /// shape a Go program has stayed in the interpreter however hot it got.
    ///
    /// Evaluation order and count are unchanged: a top-test loop evaluates the
    /// condition `n + 1` times for `n` iterations, and so does this — once on
    /// entry, then once after each body-and-post run. Rotation costs one copy
    /// of the condition's code and saves one jump per iteration.
    ///
    /// `for {}` has no condition, so it needs no entry guard and branches back
    /// on a constant `true`: one push and pop per iteration buys the same
    /// compilable shape, which an `Op::Jump` back edge does not get.
    fn compile_for(
        &mut self,
        init: &Option<Box<Stmt>>,
        cond: &Option<Expr>,
        post: &Option<Box<Stmt>>,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        if let Some(init) = init {
            self.stmt(init)?;
        }
        self.loops.push(LoopScope {
            label: label.clone(),
            ..Default::default()
        });
        // The entry guard. It leaves the loop when the condition is false on
        // arrival, which is the only thing the top copy still does.
        let guard = match cond {
            Some(c) => {
                self.expr(c)?;
                Some(self.b.emit(Op::JumpIfFalse(0), 0))
            }
            None => None,
        };
        let top = self.b.current_pos();
        for s in body {
            self.stmt(s)?;
        }
        // `continue` lands here — run the post statement, then re-test.
        let post_pos = self.b.current_pos();
        // Go 1.22: the next iteration's variable is a fresh copy of this one's,
        // and the post statement runs on the copy. A variable in a cell gets a
        // new cell holding the current value, so closures and pointers made
        // this iteration keep the old one.
        let loop_names: Vec<String> = match init.as_deref() {
            Some(Stmt::Short { names, .. }) => names.clone(),
            Some(Stmt::Var { name, .. }) => vec![name.clone()],
            _ => Vec::new(),
        };
        let boxed_names: Vec<String> = loop_names
            .into_iter()
            .filter(|n| self.boxed.contains(n))
            .collect();
        for name in &boxed_names {
            self.emit_get(name, 0);
            self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
            self.emit_set_raw(name, 0);
        }
        if let Some(p) = post {
            self.stmt(p)?;
        }
        // The back edge, always conditional. `for {}` has no condition, so it
        // branches on a constant `true` — one extra push and pop per iteration,
        // in exchange for a shape the tracing JIT will compile. An `Op::Jump`
        // here is what fusevm's recorder declines: the same `for {}` measured
        // with an unconditional back edge reports `trace-eligible=true
        // traced=false`, and with this one `traced=true`.
        match cond {
            Some(c) => self.expr(c)?,
            None => {
                self.b.emit(Op::LoadTrue, 0);
            }
        }
        self.b.emit(Op::JumpIfTrue(top), 0);
        let end = self.b.current_pos();

        let scope = self.loops.pop().unwrap();
        if let Some(jf) = guard {
            self.b.patch_jump(jf, end);
        }
        for j in scope.continues {
            self.b.patch_jump(j, post_pos);
        }
        for j in scope.breaks {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Lower a `select`: push each case's channel descriptor `(ch, is_recv,
    /// send_val)`, run `Op::Select`, then a jump table over the chosen case index
    /// the scheduler pushed (with the received value for a `case v := <-ch`).
    /// Lower a `switch` to an if/else-if chain (no implicit fallthrough — the
    /// first matching case runs, then jumps to the end). With a tag, each case
    /// tests `tag == caseExpr` (any of a comma list); without one, each case
    /// expression is itself the boolean condition.
    fn compile_switch(
        &mut self,
        init: &Option<Box<Stmt>>,
        tag: &Option<Expr>,
        cases: &[SwitchCase],
        default: &Option<Vec<Stmt>>,
        line: u32,
        label: &Option<String>,
    ) -> Result<(), String> {
        if let Some(init) = init {
            self.stmt(init)?;
        }

        // Evaluate the tag once into a temp (if present).
        let tag_tmp = if tag.is_some() {
            let n = self.temp_counter;
            self.temp_counter += 1;
            let t = format!("$sw{n}");
            Some(t)
        } else {
            None
        };
        if let (Some(t), Some(e)) = (&tag_tmp, tag) {
            let nt = self.infer(e);
            self.expr(e)?;
            let t = t.clone();
            self.types.insert(t.clone(), nt);
            self.emit_set(&t, line);
        }

        // A switch is breakable (but transparent to `continue`).
        self.loops.push(LoopScope {
            is_switch: true,
            label: label.clone(),
            ..Default::default()
        });

        let mut end_jumps = Vec::new();
        // A `fallthrough` in the previous case jumps to this case's body,
        // skipping its condition (patched when the body start is known).
        let mut pending_ft: Option<usize> = None;
        for case in cases {
            // Condition: OR of `tag == e` (tagged) or `e` (expression switch).
            let mut next_jumps = Vec::new();
            // Build: if none of the exprs match, jump to next case.
            for (k, e) in case.exprs.iter().enumerate() {
                match &tag_tmp {
                    Some(t) => {
                        let t = t.clone();
                        self.emit_get(&t, line);
                        self.expr(e)?;
                        self.emit_eq(t.as_str(), e, line);
                    }
                    None => self.expr(e)?,
                }
                // If this expr matches, fall through to the body; else try next.
                if k + 1 < case.exprs.len() {
                    // matched → jump into body; not matched → check next expr.
                    let to_body = self.b.emit(Op::JumpIfTrue(0), line);
                    next_jumps.push((true, to_body));
                } else {
                    let skip = self.b.emit(Op::JumpIfFalse(0), line);
                    next_jumps.push((false, skip));
                }
            }
            // Patch the "matched → body" jumps (and any pending fallthrough) here.
            let body_start = self.b.current_pos();
            if let Some(j) = pending_ft.take() {
                self.b.patch_jump(j, body_start);
            }
            for (is_true, j) in &next_jumps {
                if *is_true {
                    self.b.patch_jump(*j, body_start);
                }
            }
            let ends_ft = matches!(case.body.last(), Some(Stmt::Fallthrough(_)));
            for s in &case.body {
                self.stmt(s)?;
            }
            if ends_ft {
                // Transfer to the next case's body instead of ending the switch.
                pending_ft = Some(self.b.emit(Op::Jump(0), line));
            } else {
                end_jumps.push(self.b.emit(Op::Jump(0), line));
            }
            // The final "not matched → skip" jump lands on the next case.
            let next = self.b.current_pos();
            for (is_true, j) in next_jumps {
                if !is_true {
                    self.b.patch_jump(j, next);
                }
            }
        }
        // A `fallthrough` out of the last case falls into `default`.
        if let Some(j) = pending_ft.take() {
            let ds = self.b.current_pos();
            self.b.patch_jump(j, ds);
        }
        if let Some(body) = default {
            for s in body {
                self.stmt(s)?;
            }
        }

        let end = self.b.current_pos();
        for j in end_jumps {
            self.b.patch_jump(j, end);
        }
        let scope = self.loops.pop().unwrap();
        for j in scope.breaks {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Lower a type switch `switch [v :=] x.(type) { case T: … }` to a runtime
    /// type-tag dispatch: the value's tag is compared against each case type's
    /// tag; the first match binds `v` and runs its body.
    fn compile_type_switch(
        &mut self,
        init: &Option<Box<Stmt>>,
        bind: &Option<String>,
        expr: &Expr,
        cases: &[TypeSwitchCase],
        default: &Option<Vec<Stmt>>,
        line: u32,
    ) -> Result<(), String> {
        if let Some(init) = init {
            self.stmt(init)?;
        }
        let n = self.temp_counter;
        self.temp_counter += 1;
        let val = format!("$ts{n}");
        let tag = format!("$tstag{n}");
        // Stash the value and its runtime type tag.
        self.expr(expr)?;
        self.types.insert(val.clone(), NumType::Unknown);
        self.emit_set(&val, line);
        self.emit_get(&val, line);
        self.b.emit(Op::CallBuiltin(host::GTYPETAG, 1), line);
        self.types.insert(tag.clone(), NumType::Str);
        self.emit_set(&tag, line);
        // Read before a clause rebinds the name (`switch v := v.(type)`).
        let switched_ty = self.type_name(expr);

        self.loops.push(LoopScope {
            is_switch: true,
            ..Default::default()
        });
        let mut end_jumps = Vec::new();
        for case in cases {
            let mut match_jumps = Vec::new();
            let mut skip_jumps = Vec::new();
            for (k, ty) in case.types.iter().enumerate() {
                if !self.emit_type_test(&val, &tag, ty, line) {
                    // The empty interface (`any`) matches unconditionally.
                    match_jumps.push(self.b.emit(Op::Jump(0), line));
                    break;
                }
                if k + 1 < case.types.len() {
                    match_jumps.push(self.b.emit(Op::JumpIfTrue(0), line));
                } else {
                    skip_jumps.push(self.b.emit(Op::JumpIfFalse(0), line));
                }
            }
            let body_start = self.b.current_pos();
            for j in &match_jumps {
                self.b.patch_jump(*j, body_start);
            }
            // Bind the value to `v` inside the body. Go gives the binding the
            // case's own type when the case names exactly one — which is what
            // makes `v.Error()` legal under `case error:` in a program that
            // declares no error type of its own — and the switch expression's
            // type when it names several.
            if let Some(name) = bind {
                self.emit_get(&val, line);
                self.types.insert(name.clone(), NumType::Unknown);
                let bound_ty = match case.types.as_slice() {
                    [only] => only.clone(),
                    _ => switched_ty.clone(),
                };
                self.ptr_types.remove(name);
                // Bound at one concrete type, the value leaves its box.
                if self.iface_of(&bound_ty).is_none() && !self.runtime_tag(&bound_ty).is_empty() {
                    self.b.emit(Op::CallBuiltin(host::GUNNAME, 1), line);
                }
                // Like every declared type here, a pointer is recorded by its
                // base, which is what field and method lookups key on.
                self.decl_types.insert(name.clone(), base_type(&bound_ty));
                // `case *T:` of a defined scalar binds the variable's cell,
                // which a value method reads through (`Self::is_cell_ptr`).
                if bound_ty.starts_with('*') {
                    self.ptr_types.insert(name.clone(), bound_ty.clone());
                }
                self.emit_declare(name, line);
            }
            for s in &case.body {
                self.stmt(s)?;
            }
            end_jumps.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            for j in skip_jumps {
                self.b.patch_jump(j, next);
            }
        }
        if let Some(body) = default {
            if let Some(name) = bind {
                self.emit_get(&val, line);
                self.types.insert(name.clone(), NumType::Unknown);
                // `default` keeps the switched expression's own type.
                self.ptr_types.remove(name);
                self.decl_types.insert(name.clone(), switched_ty);
                self.emit_declare(name, line);
            }
            for s in body {
                self.stmt(s)?;
            }
        }
        let end = self.b.current_pos();
        for j in end_jumps {
            self.b.patch_jump(j, end);
        }
        let scope = self.loops.pop().unwrap();
        for j in scope.breaks {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// The method set of `ty` when it names a method-bearing interface — the
    /// types an assertion against it must accept.
    fn iface_of(&self, ty: &str) -> Option<&Vec<String>> {
        self.iface_methods.get(&base_type(ty))
    }

    /// The result type of a single-result method `field` called through a value
    /// of interface type `ty`, read off the method set (`context/1:lazyFlag`).
    /// `flag := in.context(pos)` then declares a `lazyFlag`, whose own methods
    /// `flag.match(op)` dispatches to.
    fn iface_result_ty(&self, ty: &str, field: &str) -> Option<String> {
        let prefix = format!("{field}/");
        let sig = self.iface_of(ty)?.iter().find(|m| m.starts_with(&prefix))?;
        let results = sig.split_once(':').map(|(_, r)| r).unwrap_or("");
        match crate::ast::split_type_list(results).as_slice() {
            [one] => Some(base_type(one)),
            _ => None,
        }
    }

    /// The runtime tag a value of written type `ty` carries ([`host::GTYPETAG`]):
    /// [`type_to_tag`], except that a pointer to a struct or to a defined
    /// scalar keeps its `*` — a value and a pointer to it are distinct dynamic
    /// types, which a type switch, an assertion and the method-set lookup all
    /// tell apart.
    fn runtime_tag(&self, ty: &str) -> String {
        let base = base_type(ty);
        if self.is_iface_ty(ty) {
            String::new()
        } else if ty.starts_with('*') && self.structs.contains(&base) || self.is_defined_ptr(ty) {
            format!("*{base}")
        } else if let Some(tag) = basic_ptr_tag(ty) {
            tag
        } else if ty.strip_prefix('*').is_some_and(is_composite_ty) {
            canonical_ty(ty)
        } else {
            type_to_tag(ty)
        }
    }

    /// Emit a test of whether the value in `val_tmp` (whose runtime type tag is
    /// in `tag_tmp`) has type `ty`, leaving a bool on the stack. Returns `false`
    /// — emitting nothing — when `ty` is the empty interface, which every value
    /// satisfies.
    ///
    /// An interface with a method set is satisfied by any type implementing every
    /// method, so it tests the method set rather than the type tag; that is what
    /// `errors.Is`/`errors.As` use (`err.(interface{ Unwrap() error })`) to walk
    /// a wrap chain without naming any concrete error type.
    fn emit_type_test(&mut self, val_tmp: &str, tag_tmp: &str, ty: &str, line: u32) -> bool {
        if let Some(ms) = self.iface_of(ty) {
            let want = ms.join(",");
            self.emit_get(val_tmp, line);
            let c = self.b.add_constant(Value::str(want));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::CallBuiltin(host::GIFACE_OK, 2), line);
            return true;
        }
        let tag = self.runtime_tag(ty);
        if tag.is_empty() {
            return false;
        }
        self.emit_get(tag_tmp, line);
        // So does an erased generic type's name, which stands for all of its
        // instances.
        let composite = is_composite_ty(&tag)
            || self
                .struct_tparams
                .contains_key(tag.trim_start_matches('*'));
        let c = self.b.add_constant(Value::str(tag));
        self.b.emit(Op::LoadConst(c), line);
        // An unboxed slice, map or func says only its kind, which is all the
        // host can hold the written type against.
        self.b.emit(
            match composite {
                true => Op::CallBuiltin(host::GTAG_IS, 2),
                false => Op::StrEq,
            },
            line,
        );
        true
    }

    /// Emit an equality compare between a tag temp and a case expression, picking
    /// string vs numeric comparison from the operand types.
    fn emit_eq(&mut self, tag_tmp: &str, case_expr: &Expr, line: u32) {
        // Both operands are already on the stack (tag, then case expr).
        let op = if self.infer(&Expr::Ident(tag_tmp.to_string())) == NumType::Str
            || self.infer(case_expr) == NumType::Str
        {
            Op::StrEq
        } else {
            Op::NumEq
        };
        self.b.emit(op, line);
    }

    /// Replace a nil channel on the stack, in a `select` case, by the program's
    /// own channel `never` ([`NIL_RECV_CHAN`] / [`NIL_SEND_CHAN`]): a case on a
    /// nil channel is never ready, and the scheduler names a channel by an
    /// index, as which a nil reads as the first one made.
    fn emit_select_chan(&mut self, never: &str, line: u32) {
        self.selects = true;
        self.b.emit(Op::CallBuiltin(host::GCHAN_HANDLE, 1), line);
        self.b.emit(Op::Dup, line);
        self.b.emit(Op::LoadInt(-1), line);
        self.b.emit(Op::NumEq, line);
        let known = self.b.emit(Op::JumpIfFalse(0), line);
        self.b.emit(Op::Pop, line);
        let idx = self.b.add_name(never);
        self.b.emit(Op::GetVar(idx), line);
        let end = self.b.current_pos();
        self.b.patch_jump(known, end);
    }

    fn compile_select(
        &mut self,
        cases: &[SelectClause],
        default: &Option<Vec<Stmt>>,
        line: u32,
    ) -> Result<(), String> {
        let n = self.temp_counter;
        self.temp_counter += 1;
        let si = format!("$si{n}");
        let sv = format!("$sv{n}");

        for c in cases {
            match &c.comm {
                SelectComm::Recv { chan, .. } => {
                    self.expr(chan)?;
                    self.emit_select_chan(NIL_RECV_CHAN, line);
                    self.b.emit(Op::LoadInt(1), line); // is_recv = 1
                    self.b.emit(Op::LoadInt(0), line); // (no send value)
                }
                SelectComm::Send { chan, val } => {
                    self.expr(chan)?;
                    // A send case on a closed channel is ready, and choosing
                    // it panics: recoverably, which the scheduler cannot do.
                    self.b
                        .emit(Op::CallBuiltin(host::GCHAN_SEND_CHECK, 1), line);
                    self.emit_panic_check(line);
                    self.emit_select_chan(NIL_SEND_CHAN, line);
                    self.b.emit(Op::LoadInt(0), line); // is_recv = 0
                    self.expr(val)?;
                }
            }
        }
        let has_default = if default.is_some() { 1 } else { 0 };
        self.b
            .emit(Op::Select(cases.len() as u8, has_default), line);
        // Stack: [recv_value, case_index] — index on top.
        self.emit_set(&si, line);
        self.emit_set(&sv, line);
        self.types.insert(si.clone(), NumType::Int);

        let mut end_jumps = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            self.emit_get(&si, line);
            self.b.emit(Op::LoadInt(i as i64), line);
            self.b.emit(Op::NumEq, line);
            let jf = self.b.emit(Op::JumpIfFalse(0), line);
            if let SelectComm::Recv {
                bind,
                ok_bind,
                chan,
                define,
            } = &c.comm
            {
                let elem = self.chan_elem_ty(chan);
                // `case v, ok := <-ch:` — a closed channel makes its receive case
                // *ready*, so this is how a select loop learns a channel is
                // finished. `ok` is false exactly for that delivery.
                if let Some(o) = ok_bind {
                    self.emit_get(&sv, line);
                    self.b.emit(Op::CallBuiltin(host::GCHAN_OK, 1), line);
                    self.emit_bind(o, *define);
                    self.types.insert(o.clone(), NumType::Bool);
                }
                if let Some(v) = bind {
                    // The value a closed channel delivers is the element type's
                    // zero, so this binding needs the same sentinel mapping
                    // every other receive gets.
                    self.emit_get(&sv, line);
                    self.emit_elem_zero(&elem, line)?;
                    self.b.emit(Op::CallBuiltin(host::GCHAN_VAL, 2), line);
                    self.emit_bind(v, *define);
                    self.types.insert(v.clone(), NumType::Unknown);
                    self.decl_types.insert(v.clone(), elem);
                }
            }
            for s in &c.body {
                self.stmt(s)?;
            }
            end_jumps.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        // The `default` case runs when no real case index matched.
        if let Some(dbody) = default {
            for s in dbody {
                self.stmt(s)?;
            }
        }
        let end = self.b.current_pos();
        for j in end_jumps {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Lower one of Go's three comma-ok expressions into a pair of temporaries.
    ///
    /// `x.(T)`, `<-ch` and `m[k]` each yield a value and a boolean when written
    /// with two names on the left, and each is legal with `:=` *and* with `=` —
    /// `v, ok = m[k]` into variables declared earlier is the idiom a loop body
    /// uses. Producing temporaries rather than binding names is what lets the
    /// declaring and the assigning statement share one lowering.
    ///
    /// `None` means `expr` is none of the three, and the caller falls through to
    /// its ordinary multi-value handling.
    fn comma_ok(&mut self, expr: &Expr, line: u32) -> Result<Option<CommaOk>, String> {
        let n = self.temp_counter;
        self.temp_counter += 1;
        match expr {
            // `ok` is whether the dynamic type matches; `v` is the value, or the
            // asserted type's zero when it does not (Go zeroes it).
            Expr::TypeAssert { expr, ty } => {
                let raw = format!("$ta{n}");
                let tag = format!("$tatag{n}");
                let ok = format!("$taok{n}");
                let val = format!("$tav{n}");
                self.expr(expr)?;
                self.types.insert(raw.clone(), NumType::Unknown);
                self.emit_set(&raw, line);
                self.emit_get(&raw, line);
                self.b.emit(Op::CallBuiltin(host::GTYPETAG, 1), line);
                self.types.insert(tag.clone(), NumType::Str);
                self.emit_set(&tag, line);
                // The empty interface, which every value satisfies, emits no
                // test at all and is always true.
                if !self.emit_type_test(&raw, &tag, ty, line) {
                    self.b.emit(Op::LoadTrue, line);
                }
                self.types.insert(ok.clone(), NumType::Bool);
                self.emit_set(&ok, line);

                self.emit_get(&ok, line);
                let to_zero = self.b.emit(Op::JumpIfFalse(0), line);
                self.emit_get(&raw, line);
                // Asserted to a concrete type, the value leaves its box.
                if self.iface_of(ty).is_none() && !self.runtime_tag(ty).is_empty() {
                    self.b.emit(Op::CallBuiltin(host::GUNNAME, 1), line);
                }
                let done = self.b.emit(Op::Jump(0), line);
                let zpos = self.b.current_pos();
                self.b.patch_jump(to_zero, zpos);
                self.emit_zero(ty, line);
                let end = self.b.current_pos();
                self.b.patch_jump(done, end);
                let (num_ty, decl_ty) = (numtype_of_ty(ty), base_type(ty));
                self.types.insert(val.clone(), num_ty);
                self.decl_types.insert(val.clone(), decl_ty.clone());
                self.emit_set(&val, line);
                Ok(Some(CommaOk {
                    value: val,
                    ok,
                    value_num_ty: num_ty,
                    value_decl_ty: decl_ty,
                }))
            }
            // `ok` is false exactly when the channel was closed and drained,
            // which the scheduler signals with a sentinel; `v` is then the
            // element type's zero.
            Expr::Recv { chan } => {
                let raw = format!("$cr{n}");
                let ok = format!("$crok{n}");
                let val = format!("$crv{n}");
                let elem = self.chan_elem_ty(chan);
                self.expr(chan)?;
                self.b.emit(Op::ChanRecv, line);
                self.types.insert(raw.clone(), NumType::Unknown);
                self.emit_set(&raw, line);

                self.emit_get(&raw, line);
                self.b.emit(Op::CallBuiltin(host::GCHAN_OK, 1), line);
                self.types.insert(ok.clone(), NumType::Bool);
                self.emit_set(&ok, line);

                self.emit_get(&raw, line);
                self.emit_elem_zero(&elem, line)?;
                self.b.emit(Op::CallBuiltin(host::GCHAN_VAL, 2), line);
                let num_ty = numtype_of_ty(&elem);
                self.types.insert(val.clone(), num_ty);
                self.decl_types.insert(val.clone(), elem.clone());
                self.emit_set(&val, line);
                Ok(Some(CommaOk {
                    value: val,
                    ok,
                    value_num_ty: num_ty,
                    value_decl_ty: elem,
                }))
            }
            // `GMAP_GET2` yields a `[value, present]` pair to destructure.
            Expr::Index { recv, index } => {
                let pair = format!("$mg{n}");
                let ok = format!("$mgok{n}");
                let val = format!("$mgv{n}");
                self.expr(recv)?;
                self.emit_map_key(recv, index)?;
                // `v, ok := m[k]` zeroes `v` on a miss exactly as `m[k]` does,
                // so it takes the same value-type zero — and the type it names
                // is what the destructured `v` is then declared as, which keeps
                // `%T` and the width-sensitive arithmetic on it right.
                let argc = self.emit_map_miss_zero(recv, line)?;
                self.b.emit(Op::CallBuiltin(host::GMAP_GET2, argc), line);
                self.types.insert(pair.clone(), NumType::Unknown);
                self.emit_set(&pair, line);

                let v_ty = match argc {
                    3 => self.elem_type_of(&self.type_name(recv)),
                    _ => String::new(),
                };
                let v_num_ty = numtype_of_ty(&v_ty);
                self.emit_get(&pair, line);
                self.b.emit(Op::LoadInt(0), line);
                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), line);
                self.types.insert(val.clone(), v_num_ty);
                self.decl_types.insert(val.clone(), v_ty.clone());
                self.emit_set(&val, line);

                self.emit_get(&pair, line);
                self.b.emit(Op::LoadInt(1), line);
                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), line);
                self.types.insert(ok.clone(), NumType::Bool);
                self.emit_set(&ok, line);
                Ok(Some(CommaOk {
                    value: val,
                    ok,
                    value_num_ty: v_num_ty,
                    value_decl_ty: v_ty,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Evaluate a call yielding `n` values and move them into temporaries of
    /// their declared types, so whatever they are assigned, passed or returned
    /// to converts them as it would a variable of that type.
    fn spill_tuple(&mut self, call: &Expr, n: usize, line: u32) -> Result<Vec<Expr>, String> {
        let base = self.temp_counter;
        self.temp_counter += 1;
        let tup = format!("$sp{base}");
        let tys = self.call_result_types(call);
        self.expr(call)?;
        self.types.insert(tup.clone(), NumType::Unknown);
        self.emit_set(&tup, line);
        let mut vals = Vec::with_capacity(n);
        for i in 0..n {
            self.emit_get(&tup, line);
            self.b.emit(Op::LoadInt(i as i64), line);
            self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), line);
            let t = format!("$spv{base}_{i}");
            let ty = tys.get(i).cloned().unwrap_or_default();
            self.types.insert(t.clone(), numtype_of_ty(&ty));
            self.decl_types.insert(t.clone(), base_type(&ty));
            if ty.starts_with('*') {
                self.ptr_types.insert(t.clone(), ty);
            }
            self.emit_set(&t, line);
            vals.push(Expr::Ident(t));
        }
        Ok(vals)
    }

    /// Whether forwarding `call`'s results as `results` converts one of them:
    /// a concrete value entering an interface is boxed with its type, so the
    /// callee's tuple cannot be handed on as it is.
    fn forward_converts(&self, call: &Expr, results: &[String]) -> bool {
        let from = self.call_result_types(call);
        from.len() == results.len()
            && from
                .iter()
                .zip(results)
                .any(|(f, t)| self.is_iface_ty(t) && !self.is_iface_ty(f) && !f.is_empty())
    }

    /// Lower a parallel assignment `t… = v…`. Right-hand sides are evaluated into
    /// temporaries *first* (so `a, b = b, a` swaps), then each temp is assigned to
    /// its target. Also handles `a, b = f()` where a call returns exactly as many
    /// values as there are targets (destructuring the returned tuple).
    fn assign_multi(&mut self, targets: &[Expr], values: &[Expr], line: u32) -> Result<(), String> {
        let n = self.temp_counter;
        self.temp_counter += 1;

        // `v, ok = m[k]` / `x.(T)` / `<-ch` — the comma-ok forms assigning to
        // *existing* variables. Same lowering as the `:=` form, only assigning
        // rather than declaring.
        if targets.len() == 2 && values.len() == 1 {
            if let Some(co) = self.comma_ok(&values[0], line)? {
                self.assign(&targets[0], AssignOp::Set, &Expr::Ident(co.value), line)?;
                self.assign(&targets[1], AssignOp::Set, &Expr::Ident(co.ok), line)?;
                return Ok(());
            }
        }

        // `a, b = f()` — one call yielding len(targets) values.
        if targets.len() >= 2
            && values.len() == 1
            && self.call_result_count(&values[0]) == Some(targets.len())
        {
            let vals = self.spill_tuple(&values[0], targets.len(), line)?;
            for (target, val) in targets.iter().zip(&vals) {
                self.assign(target, AssignOp::Set, val, line)?;
            }
            return Ok(());
        }

        // `v, _ = strconv.Atoi(s)` — a single-value (builtin-backed) call with
        // extra targets: assign the first, pad the rest with nil (the `(v, err)`
        // idiom over a call go-rs models as single-valued).
        if targets.len() > values.len()
            && values.len() == 1
            && matches!(&values[0], Expr::Call { .. })
        {
            let tmp = format!("$am{n}");
            self.types.insert(tmp.clone(), self.infer(&values[0]));
            self.decl_types
                .insert(tmp.clone(), self.type_name(&values[0]));
            self.emit_value(&values[0])?;
            self.emit_set(&tmp, line);
            self.assign(&targets[0], AssignOp::Set, &Expr::Ident(tmp), line)?;
            let niltmp = format!("$amnil{n}");
            self.b.emit(Op::LoadUndef, line);
            self.types.insert(niltmp.clone(), NumType::Unknown);
            self.emit_set(&niltmp, line);
            for target in &targets[1..] {
                self.assign(target, AssignOp::Set, &Expr::Ident(niltmp.clone()), line)?;
            }
            return Ok(());
        }

        if targets.len() != values.len() {
            return Err(format!(
                "go-rs: assignment mismatch: {} targets but {} values (line {line})",
                targets.len(),
                values.len()
            ));
        }
        // Evaluate every value into a temp, then assign to targets.
        let mut tmps = Vec::new();
        for (i, v) in values.iter().enumerate() {
            let tmp = format!("$amv{n}_{i}");
            self.types.insert(tmp.clone(), self.infer(v));
            self.decl_types.insert(tmp.clone(), self.type_name(v));
            self.emit_value(v)?;
            self.emit_set(&tmp, line);
            tmps.push(tmp);
        }
        // Go evaluates the index operands of every left-hand side before any
        // assignment happens: `i, x[i] = 2, 9` stores into the old `x[i]`.
        let assigned: HashSet<&str> = targets
            .iter()
            .filter_map(|t| match t {
                Expr::Ident(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let mut targets = targets.to_vec();
        let mut snaps = 0;
        for target in &mut targets {
            self.snapshot_index_operands(target, &assigned, n, &mut snaps, line)?;
        }
        for (target, tmp) in targets.iter().zip(tmps) {
            self.assign(target, AssignOp::Set, &Expr::Ident(tmp), line)?;
        }
        Ok(())
    }

    /// Replace each index operand inside the assignment target `target` that reads
    /// a variable the same statement assigns with a temp holding its current
    /// value (see `assign_multi`).
    fn snapshot_index_operands(
        &mut self,
        target: &mut Expr,
        assigned: &HashSet<&str>,
        n: u32,
        snaps: &mut usize,
        line: u32,
    ) -> Result<(), String> {
        match target {
            Expr::Selector { recv, .. } => {
                self.snapshot_index_operands(recv, assigned, n, snaps, line)
            }
            Expr::Index { recv, index } => {
                self.snapshot_index_operands(recv, assigned, n, snaps, line)?;
                let mut mentioned = HashSet::new();
                free_expr(index, &HashSet::new(), &mut mentioned);
                if mentioned.iter().any(|m| assigned.contains(m.as_str())) {
                    let tmp = format!("$amx{n}_{snaps}");
                    *snaps += 1;
                    self.types.insert(tmp.clone(), self.infer(index));
                    self.decl_types.insert(tmp.clone(), self.type_name(index));
                    self.emit_value(index)?;
                    self.emit_set(&tmp, line);
                    **index = Expr::Ident(tmp);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Lower an assignment `target op= value` where `target` is an lvalue: a
    /// bare identifier, an index (`x[i]`), or a struct field (`x.f`).
    fn assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        match target {
            Expr::Ident(name) => {
                if op == AssignOp::Set {
                    self.emit_rhs(name, value, true)?;
                } else {
                    self.emit_get(name, line);
                    self.expr(value)?;
                    let l = self.types.get(name).copied().unwrap_or(NumType::Unknown);
                    let r = self.infer(value);
                    let f32ish = self.is_f32(&Expr::Ident(name.clone())) || self.is_f32(value);
                    // `u /= n` / `u >>= n` read the sign bit; the target's own
                    // declared type decides, as it is the left operand.
                    let u64ish = self.is_u64(&Expr::Ident(name.clone()));
                    if !self.emit_f32_arith(assign_binop(op), f32ish, line)
                        && !self.emit_u64_arith(assign_binop(op), u64ish, line)
                    {
                        self.emit_arith(assign_binop(op), l, r, const_int(value), line);
                        // `u8++` / `i8 += n` wrap at the variable's declared width.
                        self.emit_wrap(&Expr::Ident(name.clone()), line);
                    }
                }
                self.emit_set(name, line);
            }
            Expr::Index { recv, index } => {
                self.expr(recv)?;
                self.emit_map_key(recv, index)?;
                if op == AssignOp::Set {
                    // `m[k] = v` / `xs[i] = v` stores a *copy* of a struct value,
                    // so a later write to `v` is not visible through the
                    // container — and converts an untyped constant to the
                    // element type, so `a[0] = 1` on a `[]float64` stores a
                    // float rather than an integer that only the static type
                    // says is one.
                    let elem = self.elem_type_of(&self.type_name(recv));
                    self.emit_typed(value, &elem)?;
                } else {
                    self.b.emit(Op::Dup2, line);
                    let argc = self.emit_map_miss_zero(recv, line)?;
                    self.b.emit(Op::CallBuiltin(host::GINDEX_GET, argc), line);
                    self.expr(value)?;
                    let f32ish = self.is_f32(target) || self.is_f32(value);
                    let u64ish = self.is_u64(target);
                    if !self.emit_f32_arith(assign_binop(op), f32ish, line)
                        && !self.emit_u64_arith(assign_binop(op), u64ish, line)
                    {
                        self.emit_arith(
                            assign_binop(op),
                            NumType::Unknown,
                            self.infer(value),
                            const_int(value),
                            line,
                        );
                        // `xs[i] += n` wraps at the element type's width.
                        self.emit_wrap(target, line);
                    }
                }
                self.b.emit(Op::CallBuiltin(host::GINDEX_SET, 3), line);
                self.b.emit(Op::Pop, line);
                self.emit_panic_check(line); // index out of range is recoverable
            }
            Expr::Selector { recv, field } => {
                self.expr(recv)?;
                let c = self.b.add_constant(Value::str(field.clone()));
                self.b.emit(Op::LoadConst(c), line);
                if op == AssignOp::Set {
                    // `s.f = 1` on a `float64` field stores a float, the same
                    // conversion the field's own literal `T{1}` performs.
                    let fty = self.field_ty(recv, field);
                    self.emit_typed(value, &fty)?;
                } else {
                    self.b.emit(Op::Dup2, line);
                    self.b.emit(Op::CallBuiltin(host::GFIELD_GET, 2), line);
                    self.expr(value)?;
                    let f32ish = self.is_f32(target) || self.is_f32(value);
                    let u64ish = self.is_u64(target);
                    if !self.emit_f32_arith(assign_binop(op), f32ish, line)
                        && !self.emit_u64_arith(assign_binop(op), u64ish, line)
                    {
                        self.emit_arith(
                            assign_binop(op),
                            NumType::Unknown,
                            self.infer(value),
                            const_int(value),
                            line,
                        );
                        // `s.f += n` wraps at the field's declared width.
                        self.emit_wrap(target, line);
                    }
                }
                self.b.emit(Op::CallBuiltin(host::GFIELD_SET, 3), line);
                self.b.emit(Op::Pop, line);
                self.emit_panic_check(line); // nil dereference is recoverable
            }
            // `*p = v` overwrites the struct `p` points at, in place — so the
            // variable it addresses and every other pointer to it see the write.
            // Rebinding `p` instead would leave all of them on the old value.
            Expr::Unary {
                op: UnOp::Deref,
                rhs,
            } => {
                self.expr(rhs)?;
                match op {
                    AssignOp::Set => self.emit_value(value)?,
                    // `*p op= v` is `*p = *p op v` with `p` evaluated once:
                    // read the pointee through a copy of the pointer, then
                    // apply the operator at the pointee's type, as `s.f op= v`
                    // does above.
                    _ => {
                        self.b.emit(Op::Dup, line);
                        self.b.emit(Op::CallBuiltin(host::GDEREF, 1), line);
                        self.emit_panic_check(line); // nil dereference is recoverable
                        self.expr(value)?;
                        let f32ish = self.is_f32(target) || self.is_f32(value);
                        let u64ish = self.is_u64(target);
                        if !self.emit_f32_arith(assign_binop(op), f32ish, line)
                            && !self.emit_u64_arith(assign_binop(op), u64ish, line)
                        {
                            self.emit_arith(
                                assign_binop(op),
                                NumType::Unknown,
                                self.infer(value),
                                const_int(value),
                                line,
                            );
                            self.emit_wrap(target, line);
                        }
                    }
                }
                self.b.emit(Op::CallBuiltin(host::GDEREF_SET, 2), line);
                self.b.emit(Op::Pop, line);
                self.emit_panic_check(line);
            }
            _ => {
                return Err(format!(
                    "go-rs: cannot assign to this expression (line {line})"
                ))
            }
        }
        Ok(())
    }

    /// Bind a range variable to the value on the stack: a fresh declaration
    /// for `:=`, so a function's `for _, x := range` never writes a package
    /// variable `x` (or `main`'s, which share the global scope here); an
    /// assignment for `=`.
    fn emit_bind(&mut self, name: &str, define: bool) {
        match define {
            true => self.emit_declare(name, 0),
            false => self.emit_set(name, 0),
        }
    }

    /// Lower `for [k[, v]] := range iter { body }` over a slice, map, or string.
    /// Iterates a host-computed key slice (`GRANGE_KEYS`) uniformly: `k` binds
    /// each key (index for a slice/string, key for a map); `v` binds `iter[k]`.
    fn compile_for_range(
        &mut self,
        key: &Option<String>,
        val: &Option<String>,
        define: bool,
        iter: &Expr,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        // `for v := range ch` is not an indexed walk: it receives until the
        // channel is closed and drained. Nothing about the generic path applies,
        // so it gets its own loop.
        if self.type_name(iter).starts_with("chan ") {
            return self.compile_for_range_chan(key, define, iter, body, label);
        }

        let n = self.temp_counter;
        self.temp_counter += 1;
        let it = format!("$it{n}");
        let keys = format!("$keys{n}");
        let n_keys = format!("$n{n}");
        let i = format!("$i{n}");

        // $it = iter; $keys = GRANGE_KEYS($it); $i = 0
        //
        // `range` over an *array* walks a copy: Go evaluates the range
        // expression once, and for an array that evaluation is a value copy, so
        // a write to the array inside the loop is not seen by the remaining
        // iterations. Over a slice it is the shared handle, and a write *is*
        // seen — the same expression, two behaviours, decided by the static
        // type. (Not `emit_value`, which would also copy a struct: `range` over
        // a struct is not a thing Go has.)
        self.expr(iter)?;
        let iter_ty = self.type_name(iter);
        if array_elem_ty(&iter_ty).is_some() {
            self.emit_copy_for(&iter_ty);
        }
        self.emit_set(&it, 0);

        // A slice, a fixed-size array and an integer all iterate `0 … n-1`, so
        // the key is `$i` itself and the materialized key list is pure waste —
        // an n-element allocation built only to be read back one index at a
        // time. Skipping it is also what lets the body reach native code: the
        // tracing JIT refuses a trace containing any `CallBuiltin`, and
        // `$keys[$i]` was one per iteration.
        let indexed = integer_keyed_range(&iter_ty);
        if !indexed {
            self.emit_get(&it, 0);
            self.b.emit(Op::CallBuiltin(host::GRANGE_KEYS, 1), 0);
            self.emit_set(&keys, 0);
        }
        self.b.emit(Op::LoadInt(0), 0);
        self.emit_set(&i, 0);

        // The iteration count, read once: Go fixes it when the loop starts, so
        // an `append` in the body does not lengthen the walk and a `delete`
        // does not shorten it. For a slice or array that is `len`; for an
        // integer it is the value itself (a negative one runs zero times,
        // which the `$i < $n` test already says); for a map or string it is the
        // length of the key snapshot, which nothing in the body can reach.
        if int_range_ty(&iter_ty) {
            self.emit_get(&it, 0);
        } else {
            self.emit_get(if indexed { &it } else { &keys }, 0);
            self.b.emit(Op::CallBuiltin(host::GLEN, 1), 0);
        }
        self.types.insert(n_keys.clone(), NumType::Int);
        self.emit_set(&n_keys, 0);

        self.loops.push(LoopScope {
            label: label.clone(),
            ..Default::default()
        });
        // The entry guard: `$i < $n` decides whether the loop runs at all. The
        // same test is repeated below the body as a conditional backward branch
        // — the rotated shape [`Compiler::compile_for`] explains.
        self.emit_get(&i, 0);
        self.emit_get(&n_keys, 0);
        self.b.emit(Op::NumLt, 0);
        let guard = self.b.emit(Op::JumpIfFalse(0), 0);
        let top = self.b.current_pos();

        // key := $keys[$i] — or `$i` itself where the two are the same number.
        if let Some(k) = key {
            if indexed {
                self.emit_get(&i, 0);
            } else {
                self.emit_get(&keys, 0);
                self.emit_get(&i, 0);
                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), 0);
            }
            self.emit_bind(k, define);
            self.types.insert(k.clone(), NumType::Unknown);
            if define {
                let under = self.underlying(&iter_ty);
                let kty = match map_key_ty(&under) {
                    Some(k) => k.to_string(),
                    None if iter_ty.is_empty() => String::new(),
                    None if int_range_ty(&iter_ty) => iter_ty.clone(),
                    None => "int".to_string(),
                };
                self.ptr_types.remove(k);
                if kty.starts_with('*') {
                    self.ptr_types.insert(k.clone(), kty.clone());
                }
                self.decl_types.insert(k.clone(), base_type(&kty));
            }
        }
        // val := GRANGE_VAL($it, key)  — the loop value for the current key. This
        // indexes a slice/map element but decodes the rune of a string (Go ranges
        // strings by rune, so the value is a code point, not a byte).
        if let Some(v) = val {
            self.emit_get(&it, 0);
            if indexed {
                self.emit_get(&i, 0);
            } else {
                self.emit_get(&keys, 0);
                self.emit_get(&i, 0);
                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), 0);
            }
            self.b.emit(Op::CallBuiltin(host::GRANGE_VAL, 2), 0);
            // The range variable is a *copy* of the element, so `for _, v := range
            // xs { v.N = 1 }` leaves `xs` untouched — the single most damaging
            // place aliasing showed up, because Go programs rely on it to mean
            // "read-only walk".
            // Over a string the value is the rune decoded there, an `int32`.
            let elem = if self.is_string_expr(iter) {
                "int32".to_string()
            } else {
                self.elem_type_of(&self.type_name(iter))
            };
            self.emit_copy_for(&elem);
            self.emit_bind(v, define);
            self.types.insert(v.clone(), NumType::Unknown);
            // Only when the element type is actually known: recording an empty
            // one would clobber whatever an outer declaration of this name left
            // behind, which is what `emit_narrow` and the width tags read.
            let elem = elem_of_type(&self.underlying(&iter_ty)).unwrap_or(elem);
            if !elem.is_empty() {
                self.ptr_types.remove(v);
                if elem.starts_with('*') {
                    self.ptr_types.insert(v.clone(), elem.clone());
                }
                self.decl_types.insert(v.clone(), base_type(&elem));
            }
        }

        for s in body {
            self.stmt(s)?;
        }

        // continue lands here: $i++ then re-test
        let post_pos = self.b.current_pos();
        self.emit_get(&i, 0);
        self.b.emit(Op::LoadInt(1), 0);
        self.b.emit(Op::Add, 0);
        self.emit_set(&i, 0);
        self.emit_get(&i, 0);
        self.emit_get(&n_keys, 0);
        self.b.emit(Op::NumLt, 0);
        self.b.emit(Op::JumpIfTrue(top), 0);
        let end = self.b.current_pos();

        let scope = self.loops.pop().unwrap();
        self.b.patch_jump(guard, end);
        for j in scope.continues {
            self.b.patch_jump(j, post_pos);
        }
        for j in scope.breaks {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Lower `for v := range ch`: receive until the channel is closed *and*
    /// drained, binding `v` to each value received. Go allows only the one
    /// range variable here, and it is the value, not an index.
    ///
    /// The termination test is the receive itself: the scheduler answers a
    /// drained closed channel with the sentinel (see `host::chan_closed_sentinel`),
    /// which is the same signal `v, ok := <-ch` reads. Testing "closed and
    /// empty" separately after the receive would be a race.
    fn compile_for_range_chan(
        &mut self,
        val: &Option<String>,
        define: bool,
        chan: &Expr,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        let n = self.temp_counter;
        self.temp_counter += 1;
        let ch = format!("$rch{n}");
        let raw = format!("$rcv{n}");
        let elem = self.chan_elem_ty(chan);

        // Evaluate the channel once, as Go does.
        self.expr(chan)?;
        self.emit_set(&ch, 0);

        self.loops.push(LoopScope {
            label: label.clone(),
            ..Default::default()
        });
        let top = self.b.current_pos();
        self.emit_get(&ch, 0);
        self.b.emit(Op::ChanRecv, 0);
        self.types.insert(raw.clone(), NumType::Unknown);
        self.emit_set(&raw, 0);
        // Closed and drained ends the loop.
        self.emit_get(&raw, 0);
        self.b.emit(Op::CallBuiltin(host::GCHAN_OK, 1), 0);
        let jf = self.b.emit(Op::JumpIfFalse(0), 0);
        self.loops.last_mut().expect("loop scope").breaks.push(jf);
        if let Some(v) = val {
            self.emit_get(&raw, 0);
            self.emit_bind(v, define);
            self.types.insert(v.clone(), numtype_of_ty(&elem));
            self.decl_types.insert(v.clone(), elem);
        }

        for s in body {
            self.stmt(s)?;
        }

        // `continue` re-enters at the next receive, which is also the loop top.
        let post_pos = self.b.current_pos();
        self.b.emit(Op::Jump(top), 0);
        let end = self.b.current_pos();

        let scope = self.loops.pop().expect("loop scope");
        for j in scope.continues {
            self.b.patch_jump(j, post_pos);
        }
        for j in scope.breaks {
            self.b.patch_jump(j, end);
        }
        Ok(())
    }

    /// Whether a `range` operand is a function — a func-typed value (an
    /// iterator `func(yield func(…) bool)` or a defined type over one), or a
    /// method value `l.All` — so the loop is range-over-func.
    fn is_func_iterator(&self, iter: &Expr) -> bool {
        if self.underlying(&self.type_name(iter)).starts_with("func") {
            return true;
        }
        // A declared function named directly: `for v := range seq`.
        if matches!(iter, Expr::Ident(n) if self.is_func_value(n)) {
            return true;
        }
        let Expr::Selector { recv, field } = iter else {
            return false;
        };
        let ty = base_type(&self.type_name(recv));
        !ty.is_empty() && self.methods.contains_key(&(ty, field.clone()))
    }

    /// `for k, v := range f` over a Go 1.23 iterator function: `f` is called
    /// once with a `yield` closure whose body is the loop body, and the loop
    /// ends when `f` returns. Inside the closure a `break` is `return false`
    /// (stop the iteration), a `continue` is `return true`, and a `return`
    /// from the enclosing function records its values, stops the iteration,
    /// and is performed once `f` has returned — Go's own desugaring.
    fn compile_for_range_func(
        &mut self,
        key: &Option<String>,
        val: &Option<String>,
        define: bool,
        iter: &Expr,
        body: &[Stmt],
        label: &Option<String>,
    ) -> Result<(), String> {
        let n = self.temp_counter;
        self.temp_counter += 1;
        // The loop variables are the yield closure's parameters; `for k = range
        // f` assigns them to the outer variables first.
        let mut params = Vec::new();
        let mut prologue = Vec::new();
        for (i, var) in [key, val].into_iter().enumerate() {
            let Some(var) = var else { break };
            let param = if define && var != "_" {
                var.clone()
            } else {
                format!("$rfp{n}_{i}")
            };
            if !define && var != "_" {
                prologue.push(Stmt::Assign {
                    target: Expr::Ident(var.clone()),
                    op: AssignOp::Set,
                    value: Expr::Ident(param.clone()),
                    line: 0,
                });
            }
            params.push(Param {
                name: param,
                ty: String::new(),
            });
        }
        let plan = RangeFuncReturn {
            set: format!("$rfset{n}"),
            values: (0..self.fn_results.len())
                .map(|i| format!("$rfret{n}_{i}"))
                .collect(),
        };
        let mut uses_return = false;
        let mut yield_body = prologue;
        yield_body.extend(range_func_body(body, label, &plan, &mut uses_return)?);
        yield_body.push(Stmt::Return(vec![Expr::Bool(true)], 0));
        if uses_return {
            self.stmt(&Stmt::Var {
                name: plan.set.clone(),
                ty: Some("bool".to_string()),
                init: None,
                line: 0,
            })?;
            for (name, ty) in plan.values.iter().zip(self.fn_results.clone()) {
                self.stmt(&Stmt::Var {
                    name: name.clone(),
                    ty: Some(ty),
                    init: None,
                    line: 0,
                })?;
            }
        }
        let call = Expr::Call {
            func: Box::new(iter.clone()),
            args: vec![Expr::FuncLit {
                params,
                results: vec!["bool".to_string()],
                result_names: vec![String::new()],
                body: yield_body,
                variadic: false,
            }],
            spread: false,
            line: 0,
        };
        // The capture analysis ran before this closure existed, so a variable
        // the body writes is not boxed yet and the closure would write a copy.
        // Box each one for the length of the call — the closure shares the
        // cell — and store its final value back into the plain variable after.
        let Expr::Call { args, .. } = &call else {
            unreachable!()
        };
        let Some(Expr::FuncLit { body, .. }) = args.first() else {
            unreachable!()
        };
        let mut written = Vec::new();
        assigned_idents(body, &mut written);
        let boxed_here: Vec<String> = written
            .into_iter()
            .filter(|n| !self.is_boxed(n) && !self.is_global_here(n))
            .filter(|n| {
                self.scope_has(n) || (self.scope.is_none() && self.types.contains_key(n.as_str()))
            })
            .collect();
        for name in &boxed_here {
            self.emit_get_raw(name, 0);
            self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), 0);
            self.emit_set_raw(name, 0);
            self.boxed.insert(name.clone());
        }
        self.yield_reads_globals = true;
        let called = self.stmt(&Stmt::ExprStmt(call));
        self.yield_reads_globals = false;
        called?;
        for name in &boxed_here {
            self.emit_get(name, 0);
            self.boxed.remove(name);
            self.emit_set_raw(name, 0);
        }
        if uses_return {
            let values = plan.values.iter().map(|v| Expr::Ident(v.clone())).collect();
            self.stmt(&Stmt::If {
                init: None,
                cond: Expr::Ident(plan.set.clone()),
                then: vec![Stmt::Return(values, 0)],
                els: Vec::new(),
                line: 0,
            })?;
        }
        Ok(())
    }

    /// Emit the default zero value for a declared-without-initializer variable.
    /// Emit the zero value of the *written* type `ty`. A slice or map zero is
    /// Go's typed nil — it prints as `[]` / `map[]`, has length 0, is appendable
    /// (slice) and readable (map), and still compares equal to `nil` — which the
    /// erased [`NumType`] cannot express, since it collapses `[]T`, `map[K]V` and
    /// `any` into one `Unknown`. Everything else falls through to [`Self::emit_default`].
    fn emit_zero(&mut self, ty: &str, line: u32) {
        // The zero of a type parameter is the zero of whatever the call site
        // bound it to.
        if self.cur_tparams.iter().any(|t| t == ty) {
            self.emit_get(&format!("$T_{ty}"), line);
            self.b.emit(Op::CallBuiltin(host::GZERO_OF, 1), line);
            return;
        }
        // A defined type's zero value is its base's: `var s mySlice` is a nil
        // slice, which prints `[]` and appends, not the scalar zero. (Go rejects
        // a `type` cycle, so following the chain terminates.)
        if let Some(base) = self.defined_types.get(ty).cloned() {
            if base != ty {
                self.emit_zero(&base, line);
                return;
            }
        }
        // A fixed-size array's zero is N element zeros, not nil: `var a [3]int`
        // is `[0 0 0]` and `type s struct{ a [2]string }` zeroes to `{[ ]}`.
        if let (Some(elem), Some(n)) = (array_elem_ty(ty), array_len_of(ty)) {
            let (elem, n) = (elem.to_string(), n);
            let c = self.b.add_constant(Value::str("slice"));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::LoadInt(n as i64), line);
            if self.structs.contains(&elem) {
                let _ = self.struct_lit(&elem, &[]);
            } else {
                self.emit_zero(&elem, line);
            }
            self.b.emit(Op::LoadUndef, line);
            let ec = self.b.add_constant(Value::str(elem));
            self.b.emit(Op::LoadConst(ec), line);
            self.b.emit(Op::CallBuiltin(host::GMAKE, 5), line);
            // The zero value is another of the places an array is born, so it
            // too carries the written type onto the object for `%T`/`%#v`.
            self.emit_array_tag(ty, line);
            return;
        }
        if ty.starts_with("[]") || ty.starts_with("map[") {
            let c = self.b.add_constant(Value::str(ty.to_string()));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::CallBuiltin(host::GNIL_OF, 1), line);
            return;
        }
        self.emit_default(numtype_of_ty(ty), line);
    }

    /// Emit the extra argument a map index takes: the value a *missing* key
    /// yields. Go's answer is the value type's zero — `""` for a
    /// `map[K]string`, `false` for a `map[K]bool`, a nil slice, a nil pointer,
    /// a zero struct — and the host cannot work any of that out. It sees a key
    /// that is not there and a map that does not carry its value type, so its
    /// own default is the integer `0`, which is right for exactly the numeric
    /// case. The value type is known here and nowhere else.
    ///
    /// Answers the argument count to call the builtin with: 3 when a zero was
    /// emitted, 2 when the receiver is not a statically known map — a slice or
    /// string index, or an expression whose type this pass could not name — and
    /// the host's default stands.
    ///
    /// The argument is evaluated before the call, so a struct value type costs
    /// one zero-struct construction per lookup whether the key is there or not.
    /// Every other value type's zero is a single constant-load op.
    /// Whether `ty` names a Go **comparable** type, which is the only kind a
    /// map key may have.
    ///
    /// A slice, a map and a function are not comparable, and neither is a
    /// struct or an array built out of one. A pointer is (Go compares the
    /// address), a channel is, and an interface is *statically* — the check Go
    /// makes on the dynamic type of an interface key happens at run time.
    fn comparable(&self, ty: &str) -> bool {
        let ty = ty.trim();
        if ty.starts_with('*') {
            return true;
        }
        if ty.starts_with("[]") || ty.starts_with("map[") || ty.starts_with("func(") || ty == "func"
        {
            return false;
        }
        if let Some(elem) = array_elem_ty(ty) {
            return self.comparable(elem);
        }
        // A defined type is comparable exactly when its underlying type is.
        if let Some(base) = self.defined_types.get(ty) {
            if base != ty {
                return self.comparable(base);
            }
        }
        match self.struct_fields.get(ty) {
            Some(fields) => fields.iter().all(|(_, t)| self.comparable(t)),
            None => true,
        }
    }

    /// Reject a map key type Go rejects. `go` refuses to build the program at
    /// all — `invalid map key type []int` — so go-rs does too rather than
    /// silently building a map whose keys nothing can look up.
    fn check_map_key(&self, key_ty: &str, line: u32) -> Result<(), String> {
        if self.comparable(key_ty) {
            return Ok(());
        }
        // A composite-literal type carries no line, so `0` means "unknown" and
        // the suffix is left off rather than pointing at the top of the file.
        let where_ = match line {
            0 => String::new(),
            n => format!(" (line {n})"),
        };
        Err(format!("go-rs: invalid map key type {key_ty}{where_}"))
    }

    /// The declared type of `recv.field`, or `""` when the receiver's struct
    /// type is not known here.
    fn field_ty(&self, recv: &Expr, field: &str) -> String {
        let rt = self.type_name(recv);
        self.struct_fields
            .get(&rt)
            .and_then(|fs| fs.iter().find(|(n, _)| n == field))
            .map(|(_, t)| t.clone())
            .unwrap_or_default()
    }

    /// The underlying type of `ty` — a defined type resolves to its base, so
    /// `type celsius float64` answers `float64`. (Go rejects a `type` cycle, so
    /// following the chain terminates.)
    fn underlying(&self, ty: &str) -> String {
        match self.defined_types.get(ty) {
            Some(base) if base != ty => self.underlying(base),
            // `M ~map[K]V` is written out as that map.
            _ => match self.cur_cores.iter().find(|(param, _)| param == ty) {
                Some((_, core)) => core.clone(),
                None => ty.to_string(),
            },
        }
    }

    /// Whether `e` is statically a string — a literal, or anything whose type
    /// is `string` or a defined type over it.
    fn is_string_expr(&self, e: &Expr) -> bool {
        self.underlying(&base_type(&self.type_name(e))) == "string"
    }

    /// Whether `ty` is a float type, following defined types to their base.
    fn is_float_ty(&self, ty: &str) -> bool {
        numtype_of_ty(&self.underlying(&base_type(ty))) == NumType::Float
    }

    /// Emit one call argument, converted to the parameter's declared type.
    ///
    /// Go converts an untyped constant to the parameter's type at the call, so
    /// `f(1)` on a `func f(x float64)` passes a `float64`. Without this the
    /// callee's parameter holds a `Value::Int` that only its *static* type says
    /// is a float — enough for arithmetic, which reads the static type, and not
    /// enough for `%T` or for a map key, which read the value.
    fn emit_arg(&mut self, a: &Expr, param_ty: Option<&String>) -> Result<(), String> {
        // `f(&s)` with `s` a slice or map: the callee may rebind it
        // (`*p = append(*p, v)`), which retargets the pointer object
        // ([`host::GDEREF_SET`]) — go-rs has no address for `s` itself. The
        // pointer is kept in a temporary and `s` reloaded through it once the
        // call returns ([`Self::call`]). A local `p := &s` handed on is the
        // same pointer, already in a variable.
        if self.call_depth > 0 {
            if let Some(target) = self.rebindable_addr(a).cloned() {
                let ptr = format!("$aptr{}", self.temp_counter);
                self.temp_counter += 1;
                self.expr(a)?;
                self.b.emit(Op::Dup, 0);
                self.types.insert(ptr.clone(), NumType::Unknown);
                self.emit_set(&ptr, 0);
                self.addr_writebacks.push((target, ptr));
                // Handed to an interface parameter (`fmt.Sscan(s, &b)` with
                // `b []byte`), the operand carries its pointer type.
                if param_ty.is_some_and(|t| self.is_iface_ty(t)) {
                    self.emit_iface_box(a, 0);
                }
                return Ok(());
            }
            if let Expr::Ident(p) = a {
                if let Some(target) = self.ptr_aliases.get(p).cloned() {
                    self.addr_writebacks.push((target, p.clone()));
                }
            }
        }
        match param_ty {
            Some(t) if self.is_float_ty(t) => {
                let t = self.underlying(&base_type(t));
                self.emit_typed(a, &t)
            }
            Some(t) if self.is_iface_ty(t) => self.emit_typed(a, t),
            _ => self.emit_value(a),
        }
    }

    /// Emit `m[k]`'s key, converted to the map's declared key type.
    ///
    /// An untyped constant in a `map[float64]V` index — `f[1]` — is a `float64`
    /// in Go, and once it has been pushed as a `Value::Int` nothing at run time
    /// can tell it from the integer it now looks like. The conversion therefore
    /// has to happen where the declared key type is known, which is here.
    ///
    /// Only a float key type needs it. Every other conversion [`Self::emit_typed`]
    /// would add is the identity or a struct copy, and copying a key per
    /// *lookup* is exactly the work the hash index was added to avoid.
    fn emit_map_key(&mut self, recv: &Expr, index: &Expr) -> Result<(), String> {
        match map_key_ty(&self.type_name(recv)) {
            Some(k) if self.is_float_ty(k) => {
                let k = self.underlying(&base_type(k));
                self.emit_typed(index, &k)
            }
            // A `map[any]V` key is an interface value like any other.
            Some(k) if self.is_iface_ty(k) => {
                let k = k.to_string();
                self.emit_typed(index, &k)
            }
            _ => self.expr(index),
        }
    }

    fn emit_map_miss_zero(&mut self, recv: &Expr, line: u32) -> Result<u8, String> {
        // A defined map type (`type Set map[string]bool`) misses with its
        // base's value zero.
        let container = self.underlying(&self.type_name(recv));
        let Some(v_ty) = map_value_ty(&container).map(str::to_string) else {
            return Ok(2);
        };
        if v_ty.is_empty() {
            return Ok(2);
        }
        self.emit_elem_zero(&v_ty, line)?;
        Ok(3)
    }

    fn emit_default(&mut self, nt: NumType, line: u32) {
        match nt {
            NumType::Int => self.b.emit(Op::LoadInt(0), line),
            NumType::Float => self.b.emit(Op::LoadFloat(0.0), line),
            NumType::Bool => self.b.emit(Op::LoadFalse, line),
            NumType::Str => {
                let c = self.b.add_constant(Value::str(""));
                self.b.emit(Op::LoadConst(c), line)
            }
            NumType::Unknown => self.b.emit(Op::LoadUndef, line),
        };
    }

    // ── expressions ────────────────────────────────────────────────────────

    fn expr(&mut self, e: &Expr) -> Result<(), String> {
        match e {
            // An instantiation used as a value is the function itself.
            Expr::Instantiate { name, .. } => self.expr(&Expr::Ident(name.clone()))?,
            Expr::Int(n) | Expr::Rune(n) => {
                self.b.emit(Op::LoadInt(*n), 0);
            }
            Expr::Float(f, _) => {
                self.b.emit(Op::LoadFloat(*f), 0);
            }
            Expr::Str(s) => {
                let c = self.b.add_constant(Value::str(s.clone()));
                self.b.emit(Op::LoadConst(c), 0);
            }
            Expr::Bool(b) => {
                self.b
                    .emit(if *b { Op::LoadTrue } else { Op::LoadFalse }, 0);
            }
            Expr::Ident(name) => {
                // A declared function named in a *value* position (`apply(dbl)`,
                // `f := dbl`, `[]func(int) int{dbl}`) is a function value, not a
                // variable read.
                if self.is_func_value(name) {
                    self.emit_func_value(name)?;
                    return Ok(());
                }
                self.emit_get(name, 0)
            }
            Expr::Unary { op, rhs } => {
                // `&x` / `*p` are reference/identity on go-rs's heap handles — no
                // copy, no op. Emitting the operand yields the shared handle, so a
                // pointer sees the same struct the original variable holds.
                if matches!(op, UnOp::Addr | UnOp::Deref) {
                    if matches!(op, UnOp::Addr) && self.emit_scalar_addr(rhs)? {
                        return Ok(());
                    }
                    self.expr(rhs)?;
                    // `*p` reads through a captured scalar's cell, and through an
                    // `&x` pointer object to `x`'s handle — which every reader
                    // follows anyway, but `fmt` and `%T` must see the value, not
                    // the pointer, to print `[1 2]` rather than `&[1 2]`.
                    if matches!(op, UnOp::Deref) {
                        self.b.emit(Op::CallBuiltin(host::GDEREF, 1), 0);
                    }
                    // `&T{…}` (and `new(T)`, which parses to it) allocates: the
                    // result is a pointer, which Go compares by address, not by
                    // field. Mark the fresh handle so `==` knows. Taking the
                    // address of an existing variable shares its handle, which
                    // must keep comparing as the value it already is.
                    if matches!(op, UnOp::Addr) {
                        if matches!(**rhs, Expr::StructLit { .. }) {
                            self.b.emit(Op::CallBuiltin(host::GPTR_MARK, 1), 0);
                        } else {
                            // `&x` on an existing variable cannot mark the
                            // handle — it is `x`'s, and marking it would make
                            // `x` itself compare by identity where Go compares
                            // field by field. It allocates a pointer *object*
                            // instead, which leaves `x` exactly as it was and
                            // gives the pointer an address of its own to bind,
                            // store and compare by.
                            self.b.emit(Op::CallBuiltin(host::GPTR_TO, 1), 0);
                        }
                    }
                } else if matches!(op, UnOp::Neg) && is_zero_float_const(rhs) {
                    // Go's constants have no signed zero, so the constant `-0.0`
                    // is exactly `0` and prints as `0`, not `-0`. Negating at run
                    // time would produce IEEE −0.0.
                    self.b.emit(Op::LoadFloat(0.0), 0);
                } else {
                    self.expr(rhs)?;
                    self.b.emit(
                        match op {
                            UnOp::Neg => Op::Negate,
                            UnOp::Not => Op::LogNot,
                            UnOp::BitNot => Op::BitNot,
                            UnOp::Addr | UnOp::Deref => unreachable!(),
                        },
                        0,
                    );
                    // `^uint8(0)` is 255, not -1: a sized operand wraps the
                    // result at its own width.
                    if let Some(ty) = self.sized_int_ty(e) {
                        self.emit_narrow(&ty, 0);
                    }
                }
            }
            Expr::Binary { op, lhs, rhs } => {
                // Constant float expression: evaluate exactly (rational) and round
                // to f64 once, matching Go's arbitrary-precision constant rules.
                if self.infer(e) == NumType::Float {
                    if let Some(f) = fold_const_float(e) {
                        self.b.emit(Op::LoadFloat(f), 0);
                        return Ok(());
                    }
                }
                // An untyped integer constant beside a float operand is that
                // float: `x / (1 << 63)` divides by 2^63, which no `int64` holds.
                if !matches!(op, BinOp::Shl | BinOp::Shr) {
                    if self.infer(lhs) == NumType::Float {
                        if let Some(c) = self.int_const_as_float(rhs) {
                            return self.binary(*op, lhs, &c);
                        }
                    } else if self.infer(rhs) == NumType::Float {
                        if let Some(c) = self.int_const_as_float(lhs) {
                            return self.binary(*op, &c, rhs);
                        }
                    }
                }
                self.binary(*op, lhs, rhs)?
            }
            Expr::Call {
                func,
                args,
                spread,
                line,
            } => self.call(func, args, *spread, *line)?,
            // A single-result type assertion `x.(T)` — check and panic on
            // mismatch. (The comma-ok form is handled in the `Short` statement.)
            Expr::TypeAssert { expr, ty } => {
                self.expr(expr)?;
                // An interface with a method set is satisfied by method set, not
                // by type identity, so it asserts through its own builtin (whose
                // panic names the missing method, as Go's does).
                match self.iface_of(ty) {
                    Some(ms) => {
                        let want = self.b.add_constant(Value::str(ms.join(",")));
                        self.b.emit(Op::LoadConst(want), 0);
                        let disp = self.b.add_constant(Value::str(iface_display(ty)));
                        self.b.emit(Op::LoadConst(disp), 0);
                        self.b.emit(Op::CallBuiltin(host::GASSERT_IFACE, 3), 0);
                    }
                    None => {
                        let c = self.b.add_constant(Value::str(self.runtime_tag(ty)));
                        self.b.emit(Op::LoadConst(c), 0);
                        // The interface the value is asserted out of, which a
                        // failure names.
                        let from = match self.type_name(expr) {
                            t if self.is_iface_ty(&t) => iface_display(&t),
                            _ => "interface {}".to_string(),
                        };
                        let c = self.b.add_constant(Value::str(from));
                        self.b.emit(Op::LoadConst(c), 0);
                        self.b.emit(Op::CallBuiltin(host::GASSERT, 3), 0);
                    }
                }
                self.emit_panic_check(0);
            }
            // A bare selector `x.f` is a package constant (`math.Pi`) or a
            // struct field read.
            Expr::Selector { recv, field } => {
                self.check_selector(recv, field, 0)?;
                if let Expr::Ident(pkg) = recv.as_ref() {
                    if let Some(v) = host::stdlib::resolve_const(pkg, field) {
                        let c = self.b.add_constant(v);
                        self.b.emit(Op::LoadConst(c), 0);
                        return Ok(());
                    }
                    // `strconv.ErrSyntax` / `strconv.ErrRange` are error *values*,
                    // not constants: `errors.Is` compares them by pointer, so each
                    // mention must yield the one handle the host memoizes rather
                    // than a fresh chunk constant.
                    // `os.Stdin` / `os.Stdout` / `os.Stderr` are package-level *vars* the
                    // linker synthesizes (`goroot/os_file.go`). `os` is native,
                    // so nothing rewrote the selector into the qualified name
                    // the way it would for a source package — this does.
                    if pkg == "os" && matches!(field.as_str(), "Stdin" | "Stdout" | "Stderr") {
                        let name = format!("os.{field}");
                        if self.scope_has(&name) || self.globals.contains(&name) {
                            self.emit_get(&name, 0);
                            return Ok(());
                        }
                    }
                    if pkg == "os" && field == "Args" && !self.scope_has(pkg) {
                        self.b.emit(Op::CallBuiltin(host::stdlib::OS_ARGS, 0), 0);
                        return Ok(());
                    }
                    if pkg == "strconv" && matches!(field.as_str(), "ErrSyntax" | "ErrRange") {
                        let c = self.b.add_constant(Value::str(field.clone()));
                        self.b.emit(Op::LoadConst(c), 0);
                        self.b
                            .emit(Op::CallBuiltin(host::stdlib::STRCONV_ERR, 1), 0);
                        return Ok(());
                    }
                    // A native stdlib function used as a value
                    // (`f := strings.ToUpper`) is a literal of its signature
                    // that forwards to the call — unless `pkg` is a variable.
                    if let Some(lit) = self.stdlib_func_lit(e) {
                        return self.expr(&lit);
                    }
                }
                // A *method value* (`q.Area`) or *method expression*
                // (`sq.Area`) in a value position — neither is a field read.
                if self.method_value(recv, field)? {
                    return Ok(());
                }
                self.expr(recv)?;
                let c = self.b.add_constant(Value::str(field.clone()));
                self.b.emit(Op::LoadConst(c), 0);
                self.b.emit(Op::CallBuiltin(host::GFIELD_GET, 2), 0);
                self.emit_panic_check(0); // nil dereference is recoverable
            }
            Expr::Index { recv, index } => {
                self.expr(recv)?;
                self.emit_map_key(recv, index)?;
                let argc = self.emit_map_miss_zero(recv, 0)?;
                self.b.emit(Op::CallBuiltin(host::GINDEX_GET, argc), 0);
                self.emit_panic_check(0); // index out of range is recoverable
            }
            Expr::Slice {
                recv,
                low,
                high,
                max,
            } => {
                // `recv[low:high:max]`: push recv, low, high, max — each omitted
                // bound as `undef` (0 / len / cap respectively), so a negative
                // bound a program computed still reaches the bounds check.
                self.expr(recv)?;
                for bound in [low, high, max] {
                    match bound {
                        Some(e) => self.expr(e)?,
                        None => {
                            self.b.emit(Op::LoadUndef, 0);
                        }
                    }
                }
                self.b.emit(Op::CallBuiltin(host::GSLICE_SUB, 4), 0);
                // slice bounds out of range is recoverable
                self.emit_panic_check(0);
            }
            Expr::SliceLit {
                elem_ty,
                elems,
                array_len,
            } => {
                let (elem_ty, elems) = (elem_ty.clone(), elems.clone());
                self.emit_lit_chunked(host::GSLICE_LIT, 0, 1, elems.len(), 0, |c, i| {
                    c.emit_typed(&elems[i], &elem_ty)
                })?;
                // `[N]T{…}` is one of the three places an array value is born,
                // so it carries the written type onto the object for `%T`/`%#v`.
                if let Some(n) = array_len {
                    self.emit_array_tag(&format!("[{n}]{elem_ty}"), 0);
                }
            }
            Expr::MapLit {
                key_ty,
                val_ty,
                pairs,
            } => {
                let (key_ty, val_ty, pairs) = (key_ty.clone(), val_ty.clone(), pairs.clone());
                self.check_map_key(&key_ty, 0)?;
                // The key is typed by the map's *underlying* key type, so a
                // `map[celsius]V{1: …}` stores the same `float64` a `c[1]`
                // index looks up — a defined type and its base have to agree
                // about which of the two a literal `1` becomes.
                let key_ty = self.underlying(&base_type(&key_ty));
                self.emit_lit_chunked(host::GMAP_LIT, 0, 2, pairs.len(), 0, |c, i| {
                    let (k, v) = &pairs[i];
                    c.emit_typed(k, &key_ty)?;
                    c.emit_typed(v, &val_ty)
                })?;
            }
            Expr::StructLit { type_name, fields } => self.struct_lit(type_name, fields)?,
            Expr::Make {
                is_map,
                len,
                cap,
                elem_zero,
                elem_ty,
            } => {
                if *is_map {
                    // `elem_ty` of a `make(map[K]V)` is the whole written type.
                    if let Some(k) = map_key_ty(elem_ty) {
                        self.check_map_key(k, 0)?;
                    }
                    let c = self.b.add_constant(Value::str("map"));
                    self.b.emit(Op::LoadConst(c), 0);
                    self.b.emit(Op::CallBuiltin(host::GMAKE, 1), 0);
                } else {
                    let c = self.b.add_constant(Value::str("slice"));
                    self.b.emit(Op::LoadConst(c), 0);
                    match len {
                        Some(e) => self.expr(e)?,
                        None => {
                            self.b.emit(Op::LoadInt(0), 0);
                        }
                    }
                    if self.cur_tparams.contains(&base_type(elem_ty)) {
                        self.emit_zero(&base_type(elem_ty), 0);
                    } else {
                        self.expr(elem_zero)?;
                    }
                    // `cap` defaults to `len`; `undef` tells the host "omitted",
                    // so a negative capacity a program computed is still caught.
                    match cap {
                        Some(e) => self.expr(e)?,
                        None => {
                            self.b.emit(Op::LoadUndef, 0);
                        }
                    }
                    // The element type, so replicating the one zero gives each
                    // slot its own value when the element is itself a value type
                    // (`make([][2]int, n)`, `var a [3]pt`).
                    let ec = self.b.add_constant(Value::str(elem_ty.clone()));
                    self.b.emit(Op::LoadConst(ec), 0);
                    self.b.emit(Op::CallBuiltin(host::GMAKE, 5), 0);
                    // makeslice: len/cap out of range is recoverable
                    self.emit_panic_check(0);
                }
            }
            Expr::MakeChan { cap, .. } => {
                match cap {
                    Some(e) => self.expr(e)?,
                    None => {
                        self.b.emit(Op::LoadInt(0), 0);
                    }
                }
                self.b.emit(Op::ChanMake, 0);
            }
            Expr::Recv { chan } => self.emit_recv(chan, 0)?,
            Expr::FuncLit {
                params,
                body,
                variadic,
                results,
                result_names,
            } => {
                self.emit_funclit(params, body, *variadic, results, result_names);
            }
        }
        Ok(())
    }

    /// Lower a struct composite literal, filling every declared field in
    /// declaration order (keyed elements matched by name, positional by order,
    /// omitted fields defaulted to their type's zero value).
    fn struct_lit(
        &mut self,
        type_name: &str,
        given: &[(Option<String>, Expr)],
    ) -> Result<(), String> {
        // `[]*T{{…}}` elides a *pointer* element: Go reads the inner literal as
        // `&T{…}`. The parser only has the element type's text, so the star is
        // resolved here — including the mark that makes the result a pointer
        // rather than a struct value, which is what `&T{…}` written out does.
        if let Some(inner) = type_name.strip_prefix('*') {
            let inner = inner.to_string();
            self.struct_lit(&inner, given)?;
            self.b.emit(Op::CallBuiltin(host::GPTR_MARK, 1), 0);
            return Ok(());
        }
        // A defined type over a slice or array (`type ints []int`) elides to
        // *its base's* literal. The parser reaches every elided element through
        // the struct form, because only here is the base known.
        if let Some(base) = self.defined_types.get(type_name).cloned() {
            if base != type_name {
                if let Some(elem) = array_elem_ty(&base)
                    .map(str::to_string)
                    .or_else(|| base.strip_prefix("[]").map(str::to_string))
                {
                    let lit = Expr::SliceLit {
                        elem_ty: elem,
                        elems: given.iter().map(|(_, v)| v.clone()).collect(),
                        array_len: array_len_of(&base),
                    };
                    return self.expr(&lit);
                }
            }
        }
        // `Stack[int]{…}`: the object carries its type arguments, which its
        // methods read their type parameters from.
        if let Some(i) = given
            .iter()
            .position(|(k, _)| k.as_deref() == Some(crate::ast::TARGS_FIELD))
        {
            let mut given = given.to_vec();
            let (_, inst) = given.remove(i);
            // An omitted field of type `T` is the zero value of what `T` is
            // here, so the literal is lowered with the arguments substituted.
            let decl = self.struct_fields.get(type_name).cloned();
            if let (Expr::Instantiate { targs, .. }, Some(decl), Some(names)) =
                (&inst, &decl, self.struct_tparams.get(type_name))
            {
                let bound = decl
                    .iter()
                    .map(|(f, ty)| {
                        let ty = map_type_words(ty, |w| {
                            targs.get(names.iter().position(|n| n == w)?).cloned()
                        });
                        (f.clone(), ty)
                    })
                    .collect();
                self.struct_fields.insert(type_name.to_string(), bound);
            }
            let lowered = self.struct_lit(type_name, &given);
            if let Some(decl) = decl {
                self.struct_fields.insert(type_name.to_string(), decl);
            }
            lowered?;
            if let Expr::Instantiate { targs, .. } = inst {
                let bound: Vec<Option<String>> = targs.into_iter().map(Some).collect();
                self.emit_targ_names(&bound, 0);
                let argc = bound.len() as u8 + 1;
                self.b.emit(Op::CallBuiltin(host::GSTRUCT_TARGS, argc), 0);
            }
            return Ok(());
        }
        // `new(pkg.T)` names a type of an imported package, which the parser
        // cannot see, so it is parsed as `&pkg.T{}`. A `T` that turns out not
        // to be a struct (`new(time.Duration)`) takes its own zero value.
        if given.is_empty()
            && type_name.contains('.')
            && !self.struct_fields.contains_key(type_name)
        {
            self.emit_zero(type_name, 0);
            return Ok(());
        }
        let decl = self
            .struct_fields
            .get(type_name)
            .cloned()
            .ok_or_else(|| format!("go-rs: undefined struct type `{type_name}`"))?;
        let keyed = given.iter().any(|(k, _)| k.is_some());

        let tc = self.b.add_constant(Value::str(type_name.to_string()));
        self.b.emit(Op::LoadConst(tc), 0);
        let given = given.to_vec();
        // The type name is the one fixed stack value `GSTRUCT_NEW` spends
        // before its `name,value` field pairs.
        self.emit_lit_chunked(host::GSTRUCT_NEW, 1, 2, decl.len(), 0, |c, i| {
            let (fname, fty) = &decl[i];
            let fc = c.b.add_constant(Value::str(fname.clone()));
            c.b.emit(Op::LoadConst(fc), 0);
            let value: Option<&Expr> = if keyed {
                given
                    .iter()
                    .find(|(k, _)| k.as_deref() == Some(fname))
                    .map(|(_, v)| v)
            } else {
                given.get(i).map(|(_, v)| v)
            };
            match value {
                Some(e) => c.emit_typed(e, fty),
                // A struct-typed field's zero value is a zero struct, not nil —
                // `var c counter` gives `c.mu` a usable `sync.Mutex`. A pointer
                // field (`*T`) is nil, so only the bare type recurses.
                None if c.structs.contains(fty) => c.struct_lit(fty, &[]),
                None => {
                    c.emit_zero(fty, 0);
                    Ok(())
                }
            }
        })
    }

    /// Emit the right-hand side of a binding to `name`, additionally tracking
    /// when `name` becomes a statically-known closure (so a later `name(args)`
    /// dispatches directly).
    /// `declared` says the variable already exists, so the value converts to the
    /// type recorded for it; a fresh declaration takes its type from `e`, and any
    /// type recorded under the name belongs to a global it shadows.
    fn emit_rhs(&mut self, name: &str, e: &Expr, declared: bool) -> Result<(), String> {
        // A stdlib function bound to a name (`pr := fmt.Println`) binds the
        // forwarding literal of its signature, as a closure: a variadic one then
        // packs its arguments and a two-result one destructures.
        if let Some(lit) = self.stdlib_func_lit(e) {
            return self.emit_rhs(name, &lit, declared);
        }
        // `s = nil` on a slice- or map-typed variable rebinds it to that type's
        // typed nil, so it goes on printing `[]` / `map[]` rather than `<nil>`.
        if declared && self.is_nil_literal(e) {
            if let Some(ty) = self.decl_types.get(name).cloned() {
                if ty.starts_with("[]") || ty.starts_with("map[") {
                    self.emit_zero(&ty, 0);
                    return Ok(());
                }
            }
        }
        match e {
            Expr::FuncLit {
                params,
                body,
                variadic,
                results,
                result_names,
            } => {
                let id = self.emit_funclit(params, body, *variadic, results, result_names);
                self.closure_vars.insert(name.to_string(), id);
            }
            Expr::Ident(src) if self.closure_vars.contains_key(src) => {
                let id = self.closure_vars[src];
                self.emit_value(e)?;
                self.closure_vars.insert(name.to_string(), id);
            }
            // A declared function bound to a name (`dm := divmod`): record the
            // forwarding lambda, so calls through the name resolve its signature
            // statically the way a literal's do.
            Expr::Ident(src) if self.is_func_value(src) => {
                let id = self.emit_func_value(src)?;
                self.closure_vars.insert(name.to_string(), id);
            }
            _ => {
                self.closure_vars.remove(name);
                self.emit_value(e)?;
                // `s = Celsius(3)` into an interface-typed variable boxes.
                if declared
                    && self
                        .decl_types
                        .get(name)
                        .is_some_and(|t| self.is_iface_ty(t))
                {
                    self.emit_iface_box(e, 0);
                }
            }
        }
        Ok(())
    }

    /// Emit `e` converted to the declared type `ty`, when that conversion is one
    /// Go's assignability rules perform implicitly.
    ///
    /// The case that matters is an untyped integer constant landing in a float
    /// slot: `[]float64{1, 2}`, `map[string]float64{"k": 3}`, `S{F: 3}`,
    /// `var x float64 = 3`. Go converts each to a `float64`, so the value is a
    /// float for every later operation. go-rs used to store the raw integer,
    /// which made `xs[0] / 2` take the integer-division path and made
    /// `[]float64{1e6}` print as `1000000` instead of `1e+06`.
    /// Whether `e` is the predeclared `nil` — a bare `nil` that no local or
    /// global shadows. It has no `Expr` variant of its own: it lowers as an
    /// unbound identifier, whose empty slot reads back as `Value::Undef`.
    fn is_nil_literal(&self, e: &Expr) -> bool {
        matches!(e, Expr::Ident(n)
            if n == "nil" && !self.types.contains_key(n) && !self.globals.contains(n))
    }

    /// Emit `return`'s i-th value, typed by the function's i-th declared result.
    fn emit_result(&mut self, e: &Expr, i: usize, results: &[String]) -> Result<(), String> {
        match results.get(i) {
            Some(ty) => self.emit_typed(e, ty),
            None => self.emit_value(e),
        }
    }

    fn emit_typed(&mut self, e: &Expr, ty: &str) -> Result<(), String> {
        // Stored into an interface, a defined value becomes a boxed one.
        if self.is_iface_ty(ty) {
            self.emit_value(e)?;
            self.emit_iface_box(e, 0);
            return Ok(());
        }
        // A written `nil` for a slice or map type is that type's typed nil, not
        // the untyped one — `var s []int = nil` prints `[]`, like `var s []int`.
        if self.is_nil_literal(e) && (ty.starts_with("[]") || ty.starts_with("map[")) {
            self.emit_zero(ty, 0);
            return Ok(());
        }
        // A defined type's destination is its base's: `type celsius float64`
        // takes an untyped constant as a `float64`, and a `type f32 float32`
        // rounds to 32 bits.
        let ty = &self.underlying(&base_type(ty));
        // A `float32` destination rounds to 32 bits — `var f float32 = 1.0/3.0`
        // holds the `f32` nearest one third, not the `f64` one.
        if ty == "float32" && !self.is_f32(e) {
            self.emit_value(e)?;
            let c = self.b.add_constant(Value::str("float32"));
            self.b.emit(Op::LoadConst(c), 0);
            self.b.emit(Op::CallBuiltin(host::GCONV, 2), 0);
            return Ok(());
        }
        if numtype_of_ty(ty) != NumType::Float || self.infer(e) != NumType::Int {
            return self.emit_value(e);
        }
        // A literal converts at compile time; anything else goes through the
        // runtime conversion builtin `float64(x)` uses.
        if let Expr::Int(n) | Expr::Rune(n) = e {
            self.b.emit(Op::LoadFloat(*n as f64), 0);
            return Ok(());
        }
        if let Some(Expr::Float(f, _)) = self.int_const_as_float(e) {
            self.b.emit(Op::LoadFloat(f), 0);
            return Ok(());
        }
        self.emit_value(e)?;
        let c = self.b.add_constant(Value::str("float64"));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(host::GCONV, 2), 0);
        Ok(())
    }

    /// The untyped integer constant expression `e` as a float literal, or
    /// `None` when `e` is anything else — a plain literal, which every float
    /// context already converts, included.
    fn int_const_as_float(&self, e: &Expr) -> Option<Expr> {
        match e {
            Expr::Int(_) | Expr::Rune(_) => None,
            _ => Some(Expr::Float(self.untyped_int_const(e)? as f64, None)),
        }
    }

    /// Emit `value`, then a `GSTRUCT_COPY` if its static type is a struct — Go
    /// copies a struct on assignment / parameter bind / return (slices and maps
    /// are reference types and pass through the copy unchanged).
    fn emit_value(&mut self, e: &Expr) -> Result<(), String> {
        self.expr(e)?;
        // `&x` is a pointer (a reference), so it is never copied.
        if matches!(e, Expr::Unary { op: UnOp::Addr, .. }) {
            return Ok(());
        }
        // `*p` asks for the pointed-to *value*, so it copies even though the
        // handle it evaluates to is a pointer. This is the one site where the
        // bind-time rule is inverted, and it is why the two cannot share an op:
        // `q := p` and `v := *p` reach the run time as the same handle, and only
        // the AST still knows which is which.
        let ty = self.type_name(e);
        let is_deref = matches!(
            e,
            Expr::Unary {
                op: UnOp::Deref,
                ..
            }
        );
        // `*p` of a `**T` is a pointer, which copies as one.
        if is_deref && self.static_ptr_ty(e).is_some() {
            return Ok(());
        }
        if is_deref && self.structs.contains(&base_type(&ty)) {
            self.b.emit(Op::CallBuiltin(host::GSTRUCT_COPY, 1), 0);
            return Ok(());
        }
        // A variable declared as a pointer to a struct is a reference, however
        // its handle came to be: it is not copied on the way out.
        if let Expr::Ident(n) = e {
            if self.structs.contains(&base_type(&ty))
                && self.ptr_types.get(n).is_some_and(|t| t.starts_with('*'))
            {
                return Ok(());
            }
        }
        self.emit_copy_for(&ty);
        Ok(())
    }

    /// Stamp the written `[N]T` on the fixed-size array on top of the stack, so
    /// `%T` and `%#v` can name it — an array and a slice are the same heap
    /// object, and the length is not recoverable from the elements.
    ///
    /// Only the three places an array is *born* need this: a composite literal
    /// (`[N]T{…}`), a zero value ([`Self::emit_zero`], which covers a struct
    /// field and a named result), and a `var a [N]T` declaration — whose
    /// initializer-less form lowers to a `make` that carries no type of its own.
    /// Every other array is a copy of one of those, and [`host::GARRAY_COPY`]
    /// carries the tag across.
    fn emit_array_tag(&mut self, ty: &str, line: u32) {
        let shown = self.go_type_display(ty);
        let c = self.b.add_constant(Value::str(shown));
        self.b.emit(Op::LoadConst(c), line);
        self.b.emit(Op::CallBuiltin(host::GARRAY_TAG, 2), line);
    }

    /// A written type as Go's `fmt` spells it: a declared type is qualified by
    /// its package (go-rs only compiles `package main`), and the two spelling
    /// aliases are resolved — `byte` is `uint8` and `rune` is `int32`.
    ///
    /// The rewrite is structural, so a name nested any distance inside a
    /// composite is qualified too: `[2]map[string]pt` shows as
    /// `[2]map[string]main.pt`. `%T` on a struct reads the same qualification
    /// off the object ([`host::go_type_name`]), so the two agree.
    fn go_type_display(&self, ty: &str) -> String {
        let ty = ty.trim();
        if let Some(sig) = func_sig(ty) {
            let show = |ts: &[String]| -> Vec<String> {
                ts.iter().map(|t| self.go_type_display(t)).collect()
            };
            return func_type_spelling(&show(&sig.params), sig.variadic, &show(&sig.results));
        }
        if let (Some(elem), Some(n)) = (array_elem_ty(ty), array_len_of(ty)) {
            return format!("[{n}]{}", self.go_type_display(elem));
        }
        if let Some(elem) = ty.strip_prefix("[]") {
            return format!("[]{}", self.go_type_display(elem));
        }
        if let Some(elem) = ty.strip_prefix('*') {
            return format!("*{}", self.go_type_display(elem));
        }
        if let Some(rest) = ty.strip_prefix("map[") {
            // The key may itself be a composite, so the key's own brackets have
            // to be balanced off before the closing one is the map's.
            let mut depth = 0usize;
            for (i, c) in rest.char_indices() {
                match c {
                    '[' => depth += 1,
                    ']' if depth == 0 => {
                        return format!(
                            "map[{}]{}",
                            self.go_type_display(&rest[..i]),
                            self.go_type_display(&rest[i + 1..])
                        );
                    }
                    ']' => depth -= 1,
                    _ => {}
                }
            }
            return ty.to_string();
        }
        match ty {
            "byte" => "uint8".to_string(),
            "rune" => "int32".to_string(),
            "any" | "interface{}" => "interface {}".to_string(),
            // The parser erases a function type's signature, and `%T` on a
            // closure names it `func()` for the same reason — so an array of
            // them agrees with the element it holds.
            "func" => "func()".to_string(),
            // A declared type — a struct or a defined type over any other base —
            // is qualified by its package.
            _ if self.structs.contains(ty) || self.defined_types.contains_key(ty) => {
                host::package_qualified(ty)
            }
            _ => ty.to_string(),
        }
    }

    /// `n` as the arity byte a `CallBuiltin` carries, or a compile error.
    ///
    /// fusevm holds the count in a `u8`, and a call site — unlike a composite
    /// literal — has no container to build up in chunks, so an over-long one
    /// cannot be lowered. Wrapping the count instead would drop arguments
    /// silently: `fmt.Println` with 256 of them printed a blank line. Refusing
    /// to build is the honest answer; Go itself puts no limit here, so this is
    /// a stated go-rs bound rather than a diagnosis of the program.
    fn call_arity(n: usize, what: &str, line: u32) -> Result<u8, String> {
        u8::try_from(n).map_err(|_| {
            format!(
                "go-rs: `{what}` takes at most {} arguments here, got {n} (line {line})",
                u8::MAX
            )
        })
    }

    /// Emit a composite literal of `items` items, `slots` stack values each,
    /// splitting it across as many calls as fusevm's `u8` arity byte requires.
    ///
    /// One `Op::CallBuiltin` carries at most 255 stack values, `fixed` of which
    /// the literal builtin already spends on something else (the struct
    /// literal's type name). A Go literal has no such bound — `[]int{…}` with
    /// 256 elements is ordinary — so the first chunk goes to `lit` and each
    /// later one to [`host::GLIT_EXTEND`], which appends to the container the
    /// first call left on the stack. Emitting the count as a plain `as u8`
    /// wrapped it instead, and the literal silently lost everything past the
    /// first 255 values.
    fn emit_lit_chunked(
        &mut self,
        lit: u16,
        fixed: usize,
        slots: usize,
        items: usize,
        line: u32,
        mut emit_item: impl FnMut(&mut Self, usize) -> Result<(), String>,
    ) -> Result<(), String> {
        const ARITY_MAX: usize = u8::MAX as usize;
        let head = items.min((ARITY_MAX - fixed) / slots);
        for i in 0..head {
            emit_item(self, i)?;
        }
        self.b
            .emit(Op::CallBuiltin(lit, (fixed + head * slots) as u8), line);
        // Each later chunk spends one slot on the container it extends.
        let per_chunk = (ARITY_MAX - 1) / slots;
        let mut done = head;
        while done < items {
            let k = (items - done).min(per_chunk);
            for i in done..done + k {
                emit_item(self, i)?;
            }
            self.b.emit(
                Op::CallBuiltin(host::GLIT_EXTEND, (1 + k * slots) as u8),
                line,
            );
            done += k;
        }
        Ok(())
    }

    /// Emit the value-copy a Go *value* type needs, for a value already on the
    /// stack whose static type is `ty`. A no-op for every reference type.
    ///
    /// Go has exactly two composite value types: the struct and the fixed-size
    /// array. Both are shared heap handles in go-rs, so both need an explicit
    /// copy at each site Go copies; slices, maps, channels, pointers and
    /// functions are references and must keep their handle.
    ///
    /// The array copy carries its *element* type, because the recursion cannot
    /// be decided at run time: an array and a slice are the same heap object, so
    /// only the written type says whether an element is itself an array (copy)
    /// or a slice (share).
    ///
    /// A defined type is a value type exactly when its base is: `type d
    /// [3]rune` copies as `[3]rune` does.
    fn emit_copy_for(&mut self, ty: &str) {
        let base = self.underlying(ty);
        if let Some(elem) = array_elem_ty(&base) {
            let c = self.b.add_constant(Value::str(elem.to_string()));
            self.b.emit(Op::LoadConst(c), 0);
            self.b.emit(Op::CallBuiltin(host::GARRAY_COPY, 2), 0);
        } else if self.structs.contains(ty) {
            // A *bind*: copies a struct value, shares a pointer. See
            // `host::struct_bind` for why the two cannot be one op.
            self.b.emit(Op::CallBuiltin(host::GSTRUCT_BIND, 1), 0);
        }
    }

    /// Copy the receiver already on the stack when `ty.method` was declared with
    /// a value receiver. Go binds `func (t T) m()` to a copy — `a.m()` cannot
    /// change `a` — while `func (t *T) m()` binds the struct itself, which is the
    /// shared handle go-rs already has.
    fn emit_recv_copy(&mut self, ty: &str, method: &str) {
        if self
            .value_recv_methods
            .contains(&(ty.to_string(), method.to_string()))
        {
            self.b.emit(Op::CallBuiltin(host::GSTRUCT_COPY, 1), 0);
        }
    }

    /// The receiver type a method expression names — `T` in `T.m`, `*T` in
    /// `(*T).m` — or `None` when `recv` is a value. A variable shadowing a
    /// type name is still a variable.
    fn method_expr_type(&self, recv: &Expr) -> Option<String> {
        let names_type = |n: &String| {
            (self.structs.contains(n) || self.defined_types.contains_key(n))
                && !self.decl_types.contains_key(n)
                && !self.scope_has(n)
        };
        match recv {
            Expr::Ident(n) if names_type(n) => Some(n.clone()),
            Expr::Unary {
                op: UnOp::Deref,
                rhs,
            } => match rhs.as_ref() {
                Expr::Ident(n) if names_type(n) => Some(format!("*{n}")),
                _ => None,
            },
            _ => None,
        }
    }

    /// Emit the closure a *method value* or *method expression* denotes, and
    /// answer whether the selector was one. `false` leaves an ordinary field
    /// read to the caller.
    ///
    /// Go has two forms, and they differ in where the receiver comes from:
    ///
    /// - `q.Area` is a **method value**. The receiver is evaluated and *copied*
    ///   where the value is written, so a later write to `q` is not seen
    ///   through it. That is why this emits rather than rewriting: the copy is
    ///   `emit_value`, which copies a struct and shares a pointer — so a
    ///   pointer-receiver method value still writes through, as Go's does.
    /// - `sq.Area` is a **method expression**, a plain function whose first
    ///   parameter is the receiver.
    ///
    /// Both end as a `func` literal that calls the method, so closures do the
    /// work and the call dispatches exactly as a written one would — including
    /// dynamically, when the receiver's type is an interface.
    fn method_value(&mut self, recv: &Expr, field: &str) -> Result<bool, String> {
        // `sq.Area` / `(*sq).Area` — the receiver names a *type*, not a value.
        let expr_ty = self.method_expr_type(recv);
        let is_type = expr_ty.is_some();
        let ty = expr_ty.unwrap_or_else(|| self.type_name(recv));
        if ty.is_empty() {
            return Ok(false);
        }
        let key = (base_type(&ty), field.to_string());
        // A concrete type declares the method; an interface only names it, and
        // its method set carries the shape (`Get/0:int`).
        let (arity, ptys, results) = match self.methods.get(&key) {
            Some(&arity) => (
                arity,
                self.method_param_tys.get(&key).cloned().unwrap_or_default(),
                self.method_results.get(&key).cloned().unwrap_or_default(),
            ),
            None => {
                let prefix = format!("{field}/");
                let Some(sig) = self
                    .iface_of(&ty)
                    .and_then(|ms| ms.iter().find(|m| m.starts_with(&prefix)))
                    .cloned()
                else {
                    return Ok(false);
                };
                let (head, res) = sig.split_once(':').unwrap_or((sig.as_str(), ""));
                let arity: usize = head[prefix.len()..].parse().unwrap_or(0);
                let results = match res.is_empty() {
                    true => Vec::new(),
                    false => crate::ast::split_type_list(res),
                };
                (arity, vec![String::new(); arity], results)
            }
        };
        // Every result is carried, so a method value of `Read(p []byte) (int,
        // error)` is the `func([]byte) (int, error)` a caller destructures.
        let params: Vec<Param> = (0..arity)
            .map(|i| Param {
                // Cannot collide with anything the program wrote.
                name: format!("$mp{i}"),
                ty: ptys.get(i).cloned().unwrap_or_default(),
            })
            .collect();
        let args: Vec<Expr> = params.iter().map(|p| Expr::Ident(p.name.clone())).collect();

        let (params, target) = match is_type {
            // The method expression takes its receiver as the first parameter.
            true => {
                let mut all = vec![Param {
                    name: "$mr".to_string(),
                    ty: ty.clone(),
                }];
                all.extend(params);
                (all, Expr::Ident("$mr".to_string()))
            }
            // The method value binds the receiver evaluated *here*: a value
            // receiver binds a copy (`emit_value` copies a struct), and a
            // pointer receiver binds `&recv` — the handle itself, so
            // `inc := c.Inc; inc()` increments `c`.
            false => {
                let n = self.temp_counter;
                self.temp_counter += 1;
                let tmp = format!("$mv{n}");
                let ptr_recv =
                    self.methods.contains_key(&key) && !self.value_recv_methods.contains(&key);
                if ptr_recv {
                    self.expr(recv)?;
                } else if self.structs.contains(&key.0) {
                    // A value receiver is copied even when `recv` is a
                    // pointer: `f := p.Get` binds `*p` as it is now.
                    self.expr(recv)?;
                    self.b.emit(Op::CallBuiltin(host::GDEREF, 1), 0);
                    self.emit_panic_check(0);
                    self.b.emit(Op::CallBuiltin(host::GSTRUCT_COPY, 1), 0);
                } else {
                    self.emit_value(recv)?;
                }
                self.types.insert(tmp.clone(), NumType::Unknown);
                self.decl_types.insert(tmp.clone(), ty.clone());
                self.emit_set(&tmp, 0);
                (params, Expr::Ident(tmp))
            }
        };
        let call = Expr::Call {
            func: Box::new(Expr::Selector {
                recv: Box::new(target),
                field: field.to_string(),
            }),
            args,
            spread: false,
            line: 0,
        };
        let body = match results.is_empty() {
            true => vec![Stmt::ExprStmt(call)],
            false => vec![Stmt::Return(vec![call], 0)],
        };
        self.expr(&Expr::FuncLit {
            params,
            result_names: vec![String::new(); results.len()],
            results,
            body,
            // The synthesis reads an arity out of the method tables, not a
            // signature, so a method *value* of a variadic method still binds
            // one parameter per written argument.
            variadic: false,
        })?;
        Ok(true)
    }

    /// Refuse `x.name` when it is ambiguous on `x`'s struct type, as Go's
    /// compiler does (`ambiguous selector x.name`).
    fn check_selector(&self, recv: &Expr, name: &str, line: u32) -> Result<(), String> {
        let ty = base_type(&self.type_name(recv));
        if !self.ambiguous_selectors.contains(&(ty, name.to_string())) {
            return Ok(());
        }
        let x = match recv {
            Expr::Ident(n) => n.as_str(),
            _ => "x",
        };
        Err(format!(
            "go-rs: ambiguous selector {x}.{name} (line {line})"
        ))
    }

    /// Lower a method call `recv.method(args)`. The receiver's static type names
    /// the method set; the receiver is passed as the first (deepest) argument.
    /// A *pointer*-receiver method gets the caller's own struct handle, so a
    /// field it writes is observed by the caller; a value-receiver one gets a
    /// copy ([`Self::emit_recv_copy`]) and cannot write through.
    fn method_call(
        &mut self,
        recv: &Expr,
        method: &str,
        args: &[Expr],
        spread: bool,
        line: u32,
    ) -> Result<(), String> {
        self.check_selector(recv, method, line)?;
        let ty = self.type_name(recv);

        // Static dispatch: the receiver's concrete struct type is known and
        // declares the method — a direct `Op::Call` to `T.method`.
        if let Some(&arity) = self.methods.get(&(ty.clone(), method.to_string())) {
            let variadic = self
                .variadic_methods
                .contains(&(ty.clone(), method.to_string()));
            if !variadic && arity != args.len() {
                return Err(format!(
                    "go-rs: `{ty}.{method}` takes {arity} argument(s), got {} (line {line})",
                    args.len()
                ));
            }
            // A pointer-receiver method on a defined non-struct type (`func
            // (s *Stack) Push`) can rebind the value (`*s = append(*s, v)`), and
            // a slice or integer has no address of its own to write through. It
            // is handed a cell holding the value, and whatever the method left
            // in the cell is stored back into the receiver afterwards.
            let by_value = self
                .value_recv_methods
                .contains(&(ty.clone(), method.to_string()));
            let write_back = !by_value
                && self.defined_types.contains_key(&ty)
                && !self.is_cell_ptr(recv)
                && matches!(
                    recv,
                    Expr::Ident(_) | Expr::Selector { .. } | Expr::Index { .. }
                );
            // Through a local `p := &s` of a slice or map, the method may
            // retarget the pointer (`*s = append(*s, v)`); `s` is reloaded
            // through it after the call, as for `f(p)` ([`Self::emit_arg`]).
            if let Expr::Ident(p) = recv {
                if let Some(target) = self.ptr_aliases.get(p).cloned() {
                    if self.call_depth > 0 && !by_value {
                        self.addr_writebacks.push((target, p.clone()));
                    }
                }
            }
            let cell = format!("$rcell{}", self.temp_counter);
            self.expr(recv)?;
            if write_back {
                self.temp_counter += 1;
                self.b.emit(Op::CallBuiltin(host::GCELL_NEW, 1), line);
                self.types.insert(cell.clone(), NumType::Unknown);
                self.emit_set(&cell, line);
                self.emit_get(&cell, line);
            } else if by_value && self.is_cell_ptr(recv) {
                // A value method called through such a pointer takes the value.
                self.b.emit(Op::CallBuiltin(host::GDEREF, 1), line);
            }
            self.emit_recv_copy(&ty, method);
            let param_tys = self
                .method_param_tys
                .get(&(ty.clone(), method.to_string()))
                .cloned()
                .unwrap_or_default();
            // A variadic method packs its trailing arguments into the slice its
            // last parameter binds, as a variadic function call does.
            let what = format!("`{ty}.{method}`");
            let argc = self.emit_call_operands(&param_tys, variadic, args, spread, &what, line)?;
            let idx = self.b.add_name(&format!("{ty}.{method}"));
            self.b.emit(Op::Call(idx, argc as u8 + 1), line);
            self.emit_panic_check(line);
            if write_back {
                let back = format!("{cell}v");
                self.emit_get(&cell, line);
                self.b.emit(Op::CallBuiltin(host::GCELL_GET, 1), line);
                self.types.insert(back.clone(), NumType::Unknown);
                self.decl_types.insert(back.clone(), ty.clone());
                self.emit_set(&back, line);
                self.assign(recv, AssignOp::Set, &Expr::Ident(back), line)?;
            }
            return Ok(());
        }

        // Dynamic dispatch (interface / unknown static type): a runtime
        // type-switch over every concrete type that implements `method` with a
        // matching arity, calling the one whose name matches the receiver's
        // runtime type. Every struct heap object carries its type name.
        let mut candidates: Vec<String> = self
            .methods
            .iter()
            .filter(|(key @ (_, m), &arity)| {
                m == method
                    && match self.variadic_methods.contains(key) {
                        true => args.len() + 1 >= arity,
                        false => args.len() == arity,
                    }
            })
            .map(|((t, _), _)| t.clone())
            .collect();
        candidates.sort();
        // A call on an interface-typed receiver is legal as long as the interface
        // declares the method — whether any concrete type in the program
        // implements it is irrelevant, because the assertion that produced the
        // receiver can then never succeed. (`errors.Is` calls `x.Is(target)` on
        // an `interface{ Is(error) bool }` binding; most programs define no such
        // method, and Go still compiles the call.) Anything else is a real
        // unknown-method error.
        let declared_by_iface = self
            .iface_of(&ty)
            .is_some_and(|ms| ms.iter().any(|m| m.starts_with(&format!("{method}/"))));
        if candidates.is_empty() && !declared_by_iface {
            // `p.stage(8)` where `stage` is a func-typed *field* rather than a
            // method. Go tells the two apart by the name's declaration, and a
            // type cannot declare both, so the field is what the call means:
            // read it and dispatch the value it holds, as every other
            // expression yielding a function value is dispatched. The field's
            // type may be a defined func type (`split bufio.SplitFunc`), so it
            // is read through to its base.
            if self
                .underlying(&self.field_ty(recv, method))
                .starts_with("func")
            {
                let field = Expr::Selector {
                    recv: Box::new(recv.clone()),
                    field: method.to_string(),
                };
                return self.call_value(&field, args, spread, line);
            }
            return Err(format!(
                "go-rs: no method `{method}` with {} argument(s) (line {line})",
                args.len()
            ));
        }

        let n = self.temp_counter;
        self.temp_counter += 1;
        let recv_tmp = format!("$mrecv{n}");
        let ty_tmp = format!("$mty{n}");
        self.expr(recv)?;
        self.emit_set(&recv_tmp, line);
        self.emit_get(&recv_tmp, line);
        self.b.emit(Op::CallBuiltin(host::GTYPEOF, 1), line);
        self.emit_set(&ty_tmp, line);

        let mut end_jumps = Vec::new();
        for t in &candidates {
            self.emit_get(&ty_tmp, line);
            let tc = self.b.add_constant(Value::str(t.clone()));
            self.b.emit(Op::LoadConst(tc), line);
            self.b.emit(Op::StrEq, line);
            let jf = self.b.emit(Op::JumpIfFalse(0), line);
            self.emit_get(&recv_tmp, line);
            // A method takes the value, not its interface box: a defined
            // type's, or the one around a nil `*T`.
            self.b.emit(Op::CallBuiltin(host::GUNNAME, 1), line);
            // Through a `*T` box the receiver is the pointer, and a value
            // method takes what it points at (`(*p).M()`): a scalar's cell, or
            // the `Ptr` to a defined slice or map (`&IntHeap{…}` in a
            // `heap.Interface`). Of a nil one that is a panic. A `T` box holds
            // the value itself, which `GDEREF` passes through.
            if self
                .value_recv_methods
                .contains(&(t.clone(), method.to_string()))
            {
                self.b.emit(Op::CallBuiltin(host::GDEREF, 1), line);
                self.emit_panic_check(line);
            }
            // The dispatch arm knows the concrete type, so the value-vs-pointer
            // receiver question is answerable here even though the static type
            // was not.
            self.emit_recv_copy(t, method);
            // Every candidate has the interface's signature, so its declared
            // parameter types are the ones the arguments convert to.
            let key = (t.clone(), method.to_string());
            let param_tys = self.method_param_tys.get(&key).cloned().unwrap_or_default();
            let variadic = self.variadic_methods.contains(&key);
            let what = format!("`{t}.{method}`");
            let argc = self.emit_call_operands(&param_tys, variadic, args, spread, &what, line)?;
            let idx = self.b.add_name(&format!("{t}.{method}"));
            self.b.emit(Op::Call(idx, argc as u8 + 1), line);
            end_jumps.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        // No concrete type matched: a call through a nil interface, which
        // panics; anything else yields nil.
        self.emit_get(&recv_tmp, line);
        self.b.emit(Op::CallBuiltin(host::GNIL_RECV, 1), line);
        let end = self.b.current_pos();
        for j in end_jumps {
            self.b.patch_jump(j, end);
        }
        self.emit_panic_check(line);
        Ok(())
    }

    /// The number of result values a call expression yields, if it targets a
    /// known top-level function (for multi-value-return destructuring).
    fn call_result_count(&self, e: &Expr) -> Option<usize> {
        if let Expr::Call { func, .. } = e {
            match func.as_ref() {
                Expr::Instantiate { name, .. } => {
                    return self.funcs.get(name).map(|s| s.nresults);
                }
                Expr::Ident(name) => {
                    if let Some(s) = self.funcs.get(name) {
                        return Some(s.nresults);
                    }
                    // A variable statically bound to a function literal: the
                    // literal declared its results, so `q, r := dm(…)` on a
                    // closure destructures like a declared function's tuple.
                    return self
                        .closure_vars
                        .get(name)
                        .and_then(|id| self.lambdas.get(*id as usize))
                        .map(|l| l.nresults)
                        // A variable of a function type: its signature says.
                        .or_else(|| self.sig_nresults(func));
                }
                Expr::Selector { recv, field } => {
                    // A native package function that returns `(value, error)`.
                    if let Expr::Ident(pkg) = recv.as_ref() {
                        if host::stdlib::returns_error(pkg, field) {
                            return Some(2);
                        }
                        // `fmt.Fprint*` is rewritten to the writer's own
                        // `Write`, so it returns what `Write` does — but the
                        // count is asked for before the rewrite, off the name
                        // the program wrote.
                        if pkg == "fmt"
                            && matches!(field.as_str(), "Fprintf" | "Fprint" | "Fprintln")
                        {
                            return Some(2);
                        }
                    }
                    // A method call `recv.M()` — look up M's result count on the
                    // receiver's static type. (A package call like `strings.Split`
                    // has an untyped receiver, so this yields `None`.)
                    let rt = self.type_name(recv);
                    if !rt.is_empty() {
                        // Keyed by the base type: a receiver typed `*File`
                        // (`f, err := os.Open(p)`) calls the methods declared
                        // on `File`.
                        if let Some(n) = self.method_nresults.get(&(base_type(&rt), field.clone()))
                        {
                            return Some(*n);
                        }
                        // An *interface*-typed receiver declares no method of
                        // its own, so the count comes off the method set, whose
                        // entries carry the result types (`Write/1:int,error`).
                        // Without this a call through an interface looked like
                        // it yielded one value, and `n, err := w.Write(p)` put
                        // the whole tuple in `n`.
                        let prefix = format!("{field}/");
                        if let Some(sig) = self
                            .iface_of(&rt)
                            .and_then(|ms| ms.iter().find(|m| m.starts_with(&prefix)))
                        {
                            let results = sig.split_once(':').map(|(_, r)| r).unwrap_or("");
                            return Some(match results.is_empty() {
                                true => 0,
                                false => crate::ast::split_type_list(results).len(),
                            });
                        }
                        // A func-typed *field* `p.pair(4)`: its declared type's
                        // signature.
                        return self.sig_nresults(func);
                    }
                    // A *source*-linked package's function is merged into the
                    // program under its qualified name, so `io.WriteString`'s
                    // two results are known the same way a local `func`'s are.
                    // Reached only when the receiver named no type, which is
                    // what tells a package selector from a method call.
                    if let Expr::Ident(pkg) = recv.as_ref() {
                        return self
                            .funcs
                            .get(&format!("{pkg}.{field}"))
                            .map(|sig| sig.nresults);
                    }
                }
                // Any other callee yielding a function value — `fs[i](x)`,
                // `mk()(x)` — has the result count its static type spells.
                _ => return self.sig_nresults(func),
            }
        }
        None
    }

    /// The one result type of a call through `func`, read off the signature
    /// its static type spells; `None` unless it spells exactly one result.
    fn sig_result_ty(&self, func: &Expr) -> Option<String> {
        let sig = func_sig(&self.underlying(&self.type_name(func)))?;
        match sig.results.as_slice() {
            [one] => Some(base_type(one)),
            _ => None,
        }
    }

    /// Every result type of the call `e`, when its callee is a declared
    /// function or a value whose static type spells a signature.
    fn call_result_types(&self, e: &Expr) -> Vec<String> {
        let Expr::Call { func, args, .. } = e else {
            return Vec::new();
        };
        if let Some((ty, x)) = ptr_conversion(func, args) {
            return match self.is_scalar_defined_ptr(ty) {
                true => vec![ty.to_string()],
                false => self.static_ptr_ty(x).into_iter().collect(),
            };
        }
        let (name, targs) = match func.as_ref() {
            Expr::Ident(name) => (name.as_str(), None),
            Expr::Instantiate { name, targs } => (name.as_str(), Some(targs.as_slice())),
            _ => ("", None),
        };
        if let Some(sig) = self.funcs.get(name) {
            return self.instantiate_results(name, &sig.results, args, targs);
        }
        if let Expr::FuncLit { results, .. } = func.as_ref() {
            return results.clone();
        }
        // A natively implemented stdlib function: its declared signature
        // (`strconv.ParseUint` yields a `uint64`, not an untyped integer).
        if let Some(Expr::FuncLit { results, .. }) = self.stdlib_func_lit(func) {
            return results;
        }
        // A method call: the method's declared results on the receiver's base
        // type.
        if let Expr::Selector { recv, field } = func.as_ref() {
            let rt = self.type_name(recv);
            if !rt.is_empty() {
                if let Some(rs) = self.method_results.get(&(base_type(&rt), field.clone())) {
                    return rs.clone();
                }
                // Through an interface: the results its method set declares.
                let prefix = format!("{field}/");
                let sig = self
                    .iface_of(&rt)
                    .and_then(|ms| ms.iter().find(|m| m.starts_with(&prefix)))
                    .and_then(|m| m.split_once(':'));
                if let Some((_, results)) = sig {
                    return crate::ast::split_type_list(results);
                }
            }
        }
        func_sig(&self.underlying(&self.type_name(func)))
            .map(|s| s.results)
            .unwrap_or_default()
    }

    /// The result count of a call through `func`, read off the signature its
    /// static type spells, or `None` when it spells none.
    fn sig_nresults(&self, func: &Expr) -> Option<usize> {
        func_sig(&self.underlying(&self.type_name(func))).map(|s| s.results.len())
    }

    /// Reject a multiple-value call used where one value is expected — Go's
    /// "multiple-value f() in single-value context". go-rs's tuple is a slice
    /// heap value, so without this the operand would silently be that slice.
    fn check_single_value(&self, e: &Expr, line: u32) -> Result<(), String> {
        if self.call_result_count(e).is_some_and(|n| n >= 2) {
            let name = match e {
                Expr::Call { func, .. } => match func.as_ref() {
                    Expr::Ident(n) => n.clone(),
                    Expr::Selector { recv, field } => match recv.as_ref() {
                        Expr::Ident(p) => format!("{p}.{field}"),
                        _ => field.clone(),
                    },
                    _ => String::new(),
                },
                _ => String::new(),
            };
            // Expression lowering carries no line of its own; only report one
            // when the caller had it.
            let at = if line == 0 {
                String::new()
            } else {
                format!(" (line {line})")
            };
            return Err(format!(
                "go-rs: multiple-value {name}() in single-value context{at}"
            ));
        }
        Ok(())
    }

    /// The static Go type name of an expression, or `""` when unknown. Drives
    /// method dispatch and struct value-copy.
    fn type_name(&self, e: &Expr) -> String {
        match e {
            // A string literal is an untyped constant whose default type is
            // `string`; a string has no other type to take, so naming it is what
            // lets `s := "abc"` record that `s[i]` is a byte.
            // A rune literal is an untyped constant whose default type is `rune`.
            Expr::Rune(_) => "int32".to_string(),
            Expr::Str(_) => "string".to_string(),
            Expr::Ident(n) => match self.decl_types.get(n) {
                Some(t) => t.clone(),
                // A declared function used as a value has its signature's type.
                None if self.is_func_value(n) => {
                    let sig = &self.funcs[n];
                    func_type_spelling(&sig.param_tys, sig.variadic, &sig.results)
                }
                None => String::new(),
            },
            Expr::StructLit { type_name, .. } => type_name.clone(),
            // `s[i:j]` has its operand's type, except that slicing an array
            // gives the slice type of its elements.
            Expr::Slice { recv, .. } => {
                let t = self.type_name(recv);
                match array_elem_ty(&self.underlying(&t)) {
                    Some(elem) => format!("[]{elem}"),
                    None => t,
                }
            }
            // A type assertion `x.(T)` has static type T.
            Expr::TypeAssert { ty, .. } => base_type(ty),
            // `&x` / `*p` name the same type as their operand (a `*Point` handle
            // dispatches methods and reads fields like a `Point`).
            Expr::Unary {
                op: UnOp::Addr | UnOp::Deref,
                rhs,
            } => self.type_name(rhs),
            Expr::Selector { recv, field } => {
                // A stdlib function as a value has its own signature's type.
                if let Some(lit) = self.stdlib_func_lit(e) {
                    return self.type_name(&lit);
                }
                // A package-level name of a package the linker merged in
                // (`os.Stdout`) is a global under its qualified name, and the
                // receiver names no type of its own — so the qualified name is
                // where its declared type lives.
                if let Expr::Ident(pkg) = recv.as_ref() {
                    let qualified = format!("{pkg}.{field}");
                    if self.decl_types.contains_key(pkg) {
                        // The receiver is a *variable* named like a package;
                        // fall through to the struct-field lookup below.
                    } else if let Some(t) = self.decl_types.get(&qualified) {
                        return t.clone();
                    }
                }
                // A field's declared type, looked up on the receiver's struct.
                let rt = self.type_name(recv);
                let field_ty = self
                    .struct_fields
                    .get(&rt)
                    .and_then(|fs| fs.iter().find(|(n, _)| n == field))
                    .map(|(_, t)| base_type(t));
                // Not a field: a method value `f.Read` has the method's
                // signature as its type, so `g := f.Read; n, err := g(p)`
                // destructures what the method returns.
                field_ty
                    .or_else(|| {
                        let key = (base_type(&rt), field.clone());
                        let results = self.method_results.get(&key)?;
                        let params = self.method_param_tys.get(&key)?;
                        let variadic = self.variadic_methods.contains(&key);
                        Some(func_type_spelling(params, variadic, results))
                    })
                    .unwrap_or_default()
            }
            // `(*Celsius)(&f)` is a `*Celsius`, recorded by its pointee like
            // every pointer. A pointer to any other type keeps its operand's
            // type: a struct handle carries its own type name, which a
            // conversion to another struct type over it does not change.
            Expr::Call { func, args, .. } if matches!(&**func, Expr::Ident(n) if n == "$new") => {
                args.first().map(|a| self.pointee_ty(a)).unwrap_or_default()
            }
            Expr::Call { func, args, .. } if ptr_conversion(func, args).is_some() => {
                let (ty, x) = ptr_conversion(func, args).unwrap_or(("", e));
                match self.is_scalar_defined_ptr(ty) || self.slice_to_array_ptr(ty, x).is_some() {
                    true => base_type(ty),
                    false => self.type_name(x),
                }
            }
            Expr::Call { func, .. } => match func.as_ref() {
                // `[]byte(s)` / `[]rune(s)` name the slice type they convert to,
                // which is what tells `fmt` the result is text rather than a
                // list of numbers.
                Expr::Ident(name) if matches!(name.as_str(), "[]byte" | "[]rune") => name.clone(),
                // `[]T(x)` / `map[K]V(x)` — a conversion to a written slice or
                // map type has that type.
                Expr::Ident(name)
                    if name.starts_with("[]")
                        || name.starts_with("map[")
                        || is_written_ref_type(name)
                        || array_elem_ty(name).is_some() =>
                {
                    name.clone()
                }
                // A conversion to a defined type has that type, which is the
                // only place its name enters the value flow: `Weekday(3)` is an
                // `int` at run time and a `main.Weekday` to `%T`.
                Expr::Ident(name) if self.defined_types.contains_key(name) => name.clone(),
                // A conversion to a basic type has that type: `g := int8(1)`
                // declares an `int8`, which wraps at its width and prints
                // `%T` as `int8`. A local or global of the same name shadows
                // the type.
                Expr::Ident(name)
                    if is_conversion_type(name)
                        && !self.types.contains_key(name)
                        && !self.globals.contains(name)
                        && !self.funcs.contains_key(name) =>
                {
                    name.clone()
                }
                // `any(x)` / `error(e)` is an interface value.
                Expr::Ident(name)
                    if self.iface_names.contains(name) && !self.funcs.contains_key(name) =>
                {
                    name.clone()
                }
                // The builtins `len`, `cap` and `copy` return an `int`.
                Expr::Ident(name)
                    if matches!(name.as_str(), "len" | "cap" | "copy")
                        && !self.types.contains_key(name)
                        && !self.globals.contains(name)
                        && !self.funcs.contains_key(name) =>
                {
                    "int".to_string()
                }
                Expr::Ident(name) | Expr::Instantiate { name, .. }
                    if self.generic_fns.contains_key(name) =>
                {
                    self.call_result_types(e)
                        .first()
                        .map(|t| base_type(t))
                        .unwrap_or_default()
                }
                Expr::Ident(name) => self
                    .funcs
                    .get(name)
                    .map(|s| base_type(&s.result_ty))
                    .or_else(|| self.sig_result_ty(func))
                    .unwrap_or_default(),
                // A method call has the method's declared result type:
                // `d.Next()` is a `Day`, which is what boxes it with its name
                // when it becomes an interface value (and so what lets `fmt`
                // find its `String()`).
                Expr::Selector { recv, field } => self
                    .method_result_ty
                    .get(&(base_type(&self.type_name(recv)), field.clone()))
                    .filter(|_| {
                        self.method_nresults
                            .get(&(base_type(&self.type_name(recv)), field.clone()))
                            == Some(&1)
                    })
                    .map(|t| base_type(t))
                    .or_else(|| self.sig_result_ty(func))
                    .or_else(|| self.iface_result_ty(&self.type_name(recv), field))
                    .unwrap_or_default(),
                _ => self.sig_result_ty(func).unwrap_or_default(),
            },
            // An arithmetic or bitwise result has its operands' type — a shift
            // its left operand's, any other operator the typed side's (an
            // untyped constant takes the other operand's type). Without it a
            // `rhat := un32 - q1*yn1` over `uint64`s declared an untyped
            // `rhat`, and its later comparisons and divisions went signed.
            Expr::Binary {
                op: BinOp::Shl | BinOp::Shr,
                lhs,
                ..
            } => self.type_name(lhs),
            Expr::Binary {
                op:
                    BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Mod
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
                    | BinOp::AndNot,
                lhs,
                rhs,
            } => {
                let (lr, rr) = (self.is_rune_const(lhs), self.is_rune_const(rhs));
                if lr || rr {
                    return self.rune_const_operand_ty(lhs, rhs, lr, rr);
                }
                let l = self.type_name(lhs);
                if l.is_empty() {
                    self.type_name(rhs)
                } else {
                    l
                }
            }
            // A function literal has the function type its signature spells.
            Expr::FuncLit {
                params,
                results,
                variadic,
                ..
            } => {
                let tys: Vec<String> = params.iter().map(|p| p.ty.clone()).collect();
                func_type_spelling(&tys, *variadic, results)
            }
            // A slice literal names its own type, so a variable bound to one
            // records `[]T` and an element's declared type is recoverable.
            // A slice literal names its own reference type; an array literal
            // names the *value* type `[N]T`, which is what makes a binding to
            // one copy at every site Go copies.
            Expr::SliceLit {
                elem_ty,
                array_len: Some(n),
                ..
            } => format!("[{n}]{elem_ty}"),
            Expr::SliceLit { elem_ty, .. } => format!("[]{elem_ty}"),
            Expr::Make {
                is_map, elem_ty, ..
            } if !is_map => format!("[]{elem_ty}"),
            // A map literal / `make(map[K]V)` names its own type the same way, so
            // an element's declared type is recoverable from the variable.
            Expr::MapLit { key_ty, val_ty, .. } => format!("map[{key_ty}]{val_ty}"),
            // A map `make` records the whole written type in `elem_ty`.
            Expr::Make { elem_ty, .. } => elem_ty.clone(),
            // `make(chan T)` names `chan T`, so a variable bound to one keeps the
            // element type a closed receive needs the zero value of.
            Expr::MakeChan { elem_ty, .. } => format!("chan {elem_ty}"),
            // `<-ch` has the channel's element type.
            Expr::Recv { chan } => self.chan_elem_ty(chan),
            // `s[i]` / `m[k]` has the container's element type. Naming it is what
            // makes an indexed read of a struct element copy (Go value
            // semantics): `e := xs[0]; e.N = 1` must not write through to `xs[0]`.
            // Indexing a string yields a byte, not a rune: `s[0] - 200` wraps at
            // eight bits and `%T` names it `uint8`.
            Expr::Index { recv, .. } if self.is_string_expr(recv) => "uint8".to_string(),
            Expr::Index { recv, .. } => self.elem_type_of(&self.underlying(&self.type_name(recv))),
            _ => String::new(),
        }
    }

    /// Whether `e` is an untyped integer constant expression with a rune
    /// literal in it (`'a'`, `'z' - 'a' + 1`), whose default type is `rune`.
    fn is_rune_const(&self, e: &Expr) -> bool {
        mentions_rune_literal(e) && self.untyped_int_const(e).is_some()
    }

    /// The type of a binary operation with an untyped rune constant operand.
    /// The constant converts to the other operand's type when that one is
    /// typed (`'a' + n` is `n`'s type, `1.5 * 'a'` a `float64`); two untyped
    /// integer constants give the rune its default kind's rank, `rune`. A
    /// non-constant operand of unknown type leaves the result unknown.
    fn rune_const_operand_ty(&self, lhs: &Expr, rhs: &Expr, lr: bool, rr: bool) -> String {
        for (rune_side, other) in [(lr, rhs), (rr, lhs)] {
            if !rune_side {
                continue;
            }
            if matches!(other, Expr::Float(..)) {
                return "float64".to_string();
            }
            if self.is_rune_const(other) || self.untyped_int_const(other).is_some() {
                continue;
            }
            return self.type_name(other);
        }
        "int32".to_string()
    }

    /// The element type of a written container type: `[]T` and `map[K]V` name
    /// `T` and `V`. Anything else has no element type.
    fn elem_type_of(&self, container: &str) -> String {
        if let Some(elem) = array_elem_ty(container) {
            return base_type(elem);
        }
        if let Some(elem) = container.strip_prefix("[]") {
            return base_type(elem);
        }
        base_type(map_value_ty(container).unwrap_or(""))
    }

    /// Emit one operand of a comparison. `*p` loads the pointed-to struct as a
    /// *value*, so `*a == *b` compares fields even when `a` and `b` are distinct
    /// pointers; go-rs's deref is a no-op on the shared handle, so the load is
    /// made explicit here (the copy is discarded right after the compare).
    fn emit_compare_operand(&mut self, e: &Expr) -> Result<(), String> {
        self.check_single_value(e, 0)?;
        self.expr(e)?;
        if matches!(
            e,
            Expr::Unary {
                op: UnOp::Deref,
                ..
            }
        ) && self.static_ptr_ty(e).is_none()
        {
            self.b.emit(Op::CallBuiltin(host::GSTRUCT_COPY, 1), 0);
        }
        Ok(())
    }

    /// Lower `errors.As(err, &target)`: walk `err`'s tree for an error whose
    /// dynamic type is `target`'s, assign it to `target` on a hit, and leave the
    /// hit/miss bool on the stack (the call sits in expression position).
    ///
    /// Go reads the target's type off the `*T` pointer with reflectlite and
    /// stores through it; go-rs takes the type from the target's declaration and
    /// assigns the variable directly, which needs no reflection and no pointer
    /// write-back. A target whose type go-rs cannot name is rejected rather than
    /// silently never matching.
    fn errors_as(&mut self, args: &[Expr], line: u32) -> Result<(), String> {
        let [err, target] = args else {
            return Err(format!(
                "go-rs: errors.As takes 2 arguments, got {} (line {line})",
                args.len()
            ));
        };
        let Expr::Unary {
            op: UnOp::Addr,
            rhs: target,
        } = target
        else {
            return Err(format!(
                "go-rs: errors.As: second argument must be `&target` (line {line})"
            ));
        };
        let ty = self.type_name(target);
        // The dynamic type to look for is the target's own type, and for a
        // struct that is `*T` or `T`. A `var v *T` target says which; failing
        // that, a struct whose `Error` has a pointer receiver can only be
        // matched as `*T`, since `T` does not implement `error`.
        let base = base_type(&ty);
        let declared_ptr = matches!(&**target, Expr::Ident(n) if self.ptr_struct_vars.contains(n));
        let only_ptr_errs = self.structs.contains(&base)
            && !self
                .value_recv_methods
                .contains(&(base.clone(), "Error".to_string()));
        // A `var target *Code` of a defined scalar is a `*T` tag of its own.
        let scalar_ptr = match &**target {
            Expr::Ident(n) => self
                .ptr_types
                .get(n)
                .filter(|t| self.is_scalar_defined_ptr(t))
                .cloned(),
            _ => None,
        };
        let tag = match (declared_ptr || only_ptr_errs, &scalar_ptr) {
            (true, _) => format!("*{base}"),
            (false, Some(t)) => self.runtime_tag(t),
            (false, None) => self.runtime_tag(&ty),
        };
        if ty.is_empty() {
            return Err(format!(
                "go-rs: errors.As: cannot determine the target's type (line {line})"
            ));
        }
        let n = self.temp_counter;
        self.temp_counter += 1;
        let tup = format!("$as{n}");
        let ok = format!("$asok{n}");
        self.call(
            &Expr::Ident("errors.asTag".to_string()),
            &[err.clone(), Expr::Str(tag)],
            false,
            line,
        )?;
        self.types.insert(tup.clone(), NumType::Unknown);
        self.emit_set(&tup, line);
        // ok = tuple[1]
        self.emit_get(&tup, line);
        self.b.emit(Op::LoadInt(1), line);
        self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), line);
        self.types.insert(ok.clone(), NumType::Bool);
        self.emit_set(&ok, line);
        // Go leaves the target untouched on a miss.
        self.emit_get(&ok, line);
        let skip = self.b.emit(Op::JumpIfFalse(0), line);
        let hit = format!("$ashit{n}");
        self.emit_get(&tup, line);
        self.b.emit(Op::LoadInt(0), line);
        self.b.emit(Op::CallBuiltin(host::GINDEX_GET, 2), line);
        // The pointer leaves its interface box for the `*T` variable.
        if declared_ptr || scalar_ptr.is_some() {
            self.b.emit(Op::CallBuiltin(host::GUNNAME, 1), line);
        }
        self.types.insert(hit.clone(), NumType::Unknown);
        self.decl_types.insert(hit.clone(), ty);
        self.emit_set(&hit, line);
        self.assign(target, AssignOp::Set, &Expr::Ident(hit), line)?;
        let end = self.b.current_pos();
        self.b.patch_jump(skip, end);
        self.emit_get(&ok, line);
        Ok(())
    }

    fn binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Result<(), String> {
        // An integral untyped float constant (`1e6`) beside a typed integer
        // takes that integer's type: `n / 1e6` is an integer division.
        for (flip, c, other) in [(false, rhs, lhs), (true, lhs, rhs)] {
            if let Expr::Float(f, _) = c {
                let integral = f.fract() == 0.0 && f.abs() < 9.0e18;
                let typed_int = self.infer(other) == NumType::Int
                    && self.untyped_int_const(other).is_none()
                    && !matches!(other, Expr::Int(_) | Expr::Rune(_));
                let arith = !matches!(op, BinOp::And | BinOp::Or);
                if integral && typed_int && arith {
                    let lit = Expr::Int(*f as i64);
                    return if flip {
                        self.binary(op, &lit, other)
                    } else {
                        self.binary(op, other, &lit)
                    };
                }
            }
        }
        // Go rejects an integer division by a constant zero at compile time;
        // a float one is `±Inf` / `NaN` at run time.
        if matches!(op, BinOp::Div | BinOp::Mod)
            && self.untyped_int_const(rhs) == Some(0)
            && (self.infer(lhs) == NumType::Int || self.untyped_int_const(lhs).is_some())
        {
            return Err("go-rs: invalid operation: division by zero".to_string());
        }
        // Short-circuit logical operators.
        match op {
            BinOp::And => {
                self.expr(lhs)?;
                let jf = self.b.emit(Op::JumpIfFalseKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                self.expr(rhs)?;
                let end = self.b.current_pos();
                self.b.patch_jump(jf, end);
                return Ok(());
            }
            BinOp::Or => {
                self.expr(lhs)?;
                let jt = self.b.emit(Op::JumpIfTrueKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                self.expr(rhs)?;
                let end = self.b.current_pos();
                self.b.patch_jump(jt, end);
                return Ok(());
            }
            _ => {}
        }

        // An `==`/`!=` with an interface operand is decided by dynamic type
        // before value, which neither native op can do: `Op::NumEq` on an `int`
        // beside a `float64` is answered inside fusevm by promoting the integer,
        // so the frontend is never asked. Route it to the builtin that holds
        // Go's rule. Only `==`/`!=` — an interface is unordered, so `<` on two
        // of them is a Go compile error and never reaches here.
        if matches!(op, BinOp::Eq | BinOp::Ne) && (self.is_iface(lhs) || self.is_iface(rhs)) {
            // The concrete side is converted to the interface type first, as
            // Go does, so a defined value is compared with its type.
            self.emit_compare_operand(lhs)?;
            self.emit_iface_box(lhs, 0);
            self.emit_compare_operand(rhs)?;
            self.emit_iface_box(rhs, 0);
            self.b.emit(Op::LoadInt(i64::from(op == BinOp::Ne)), 0);
            self.b.emit(Op::CallBuiltin(host::GIFACE_EQ, 3), 0);
            return Ok(());
        }

        // Comparisons pick string vs numeric ops from the operand types.
        if let Some(strcmp) = str_compare_op(op) {
            let is_str = self.infer(lhs) == NumType::Str || self.infer(rhs) == NumType::Str;
            // Go compares at one type: an untyped constant beside a `float32`
            // becomes a `float32`, so `float32(0.1) == 0.1` is true where
            // comparing the `f32` against the `f64` 0.1 would be false. Only one
            // side can be untyped in a legal program, so rounding both is safe.
            let f32ish = self.is_f32(lhs) || self.is_f32(rhs);
            // An ordered comparison of unsigned 64-bit operands reads the sign
            // bit, so it goes through the unsigned builtin. `==`/`!=` do not —
            // equal bit patterns are equal at either signedness.
            let u64ish = !is_str && (self.is_u64(lhs) || self.is_u64(rhs));
            self.emit_compare_operand(lhs)?;
            self.emit_f32_round(f32ish && !self.is_f32(lhs));
            self.emit_compare_operand(rhs)?;
            self.emit_f32_round(f32ish && !self.is_f32(rhs));
            if self.emit_u64_arith(op, u64ish, 0) {
                return Ok(());
            }
            self.b
                .emit(if is_str { strcmp } else { num_compare_op(op) }, 0);
            return Ok(());
        }

        // Arithmetic.
        self.check_single_value(lhs, 0)?;
        self.check_single_value(rhs, 0)?;
        let l = self.infer(lhs);
        let r = self.infer(rhs);
        let f32ish = self.is_f32(lhs) || self.is_f32(rhs);
        self.expr(lhs)?;
        self.expr(rhs)?;
        if self.emit_f32_arith(op, f32ish, 0) {
            return Ok(());
        }
        // `/`, `%` and `>>` are the arithmetic operators whose result depends on
        // the sign bit; at an unsigned 64-bit type they take the unsigned form.
        // A shift's type is the left operand's alone — `int8 >> uint` is a
        // signed (arithmetic) shift however the *count* is typed.
        let u64ish = match op {
            BinOp::Shl | BinOp::Shr => self.is_u64(lhs),
            _ => self.is_u64(lhs) || self.is_u64(rhs),
        };
        if self.emit_u64_arith(op, u64ish, 0) {
            return Ok(());
        }
        self.emit_arith(op, l, r, const_int(rhs), 0);
        // Go's arithmetic is fixed-width: a sized operand makes the result wrap
        // at its own width, not at 64 bits.
        self.emit_wrap(
            &Expr::Binary {
                op,
                lhs: Box::new(lhs.clone()),
                rhs: Box::new(rhs.clone()),
            },
            0,
        );
        Ok(())
    }

    /// Bring the arithmetic result on the stack to the width of `e`'s type: a
    /// sized integer wraps, and a type parameter's value wraps or rounds at the
    /// type the call bound the parameter to.
    fn emit_wrap(&mut self, e: &Expr, line: u32) {
        if let Some(ty) = self.sized_int_ty(e) {
            self.emit_narrow(&ty, line);
            return;
        }
        if self.cur_tparams.is_empty()
            || matches!(e, Expr::Binary { op, .. } if str_compare_op(*op).is_some())
        {
            return;
        }
        let ty = self.type_name(e);
        if self.cur_tparams.contains(&ty) && self.static_ptr_ty(e).is_none() {
            self.emit_get(&format!("$T_{ty}"), line);
            self.b.emit(Op::CallBuiltin(host::GCONV, 2), line);
        }
    }

    /// Whether `e`'s static Go type is an interface — `any`/`interface{}`,
    /// `error`, or an interface the program declares.
    ///
    /// This is what makes the dynamic-type rule reachable without putting a
    /// builtin call on every `==`: a comparison of two concrete types is decided
    /// by the type checker, so the native op is already right for it.
    fn is_iface(&self, e: &Expr) -> bool {
        let ty = base_type(&self.type_name(e));
        matches!(ty.as_str(), "interface{}" | "interface{ }") || self.iface_names.contains(&ty)
    }

    /// Whether a written type is an interface type — a value stored into one
    /// is converted to an interface value.
    fn is_iface_ty(&self, ty: &str) -> bool {
        ty.starts_with("interface{")
            || self.iface_names.contains(ty)
            || self.iface_methods.contains_key(ty)
    }

    /// Whether `e` names a pointer held as a cell — see [`Self::cell_ptrs`] —
    /// or a local bound to one (`p := &v`, `var p *Count`), whose declared
    /// type is `*T` for a defined non-struct `T` — or an element or field
    /// declared so (`xs[0]` of a `[]*Count`).
    fn is_cell_ptr(&self, e: &Expr) -> bool {
        match e {
            Expr::Ident(n) => {
                self.cell_ptrs.contains(n)
                    || self.ptr_types.get(n).is_some_and(|t| {
                        t.starts_with('*') && self.defined_types.contains_key(&base_type(t))
                    })
            }
            Expr::Index { recv, .. } => self
                .elem_ty_of(recv)
                .is_some_and(|t| self.is_defined_ptr(&t)),
            Expr::Selector { recv, field } => self.is_defined_ptr(&self.field_ty(recv, field)),
            // `(*T)(p).m()`, `x.(*T).m()`.
            _ => self
                .static_ptr_ty(e)
                .is_some_and(|t| self.is_defined_ptr(&t)),
        }
    }

    /// The synthesized `$stringifyAll_T` for a `fmt` operand whose static type
    /// is a slice or array of a type `T` that `fmt` prints through its
    /// `String()` / `Error()` method, or through such a field, or `None`.
    fn stringify_all_helper(&self, e: &Expr) -> Option<String> {
        let ty = self.underlying(&self.type_name(e));
        let elem = ty.strip_prefix("[]").or_else(|| array_elem_ty(&ty))?;
        self.stringify_elems_helper(elem)
    }

    /// For a `fmt` operand of static type `map[K]V` where `K` or `V` prints
    /// through a method: the `$stringifyAll_T` helper rendering its keys and
    /// the one rendering its values, `None` for a side printed plainly.
    fn stringify_map_helpers(&self, e: &Expr) -> Option<(Option<String>, Option<String>)> {
        let ty = self.underlying(&self.type_name(e));
        let (k, v) = map_split(&ty)?;
        let helpers = (
            self.stringify_elems_helper(k),
            self.stringify_elems_helper(v),
        );
        (helpers.0.is_some() || helpers.1.is_some()).then_some(helpers)
    }

    /// The `$stringifyAll_T` helper that renders `[]elem` through `String()` /
    /// `Error()`, or `None` when an `elem` value prints plainly.
    fn stringify_elems_helper(&self, elem: &str) -> Option<String> {
        // Elements of an interface type carry their own dynamic types, and one
        // helper serves every such slice.
        if self.is_iface_ty(elem) {
            let helper = "$stringifyAll_any".to_string();
            return self.funcs.contains_key(&helper).then_some(helper);
        }
        let base = base_type(elem);
        // A `[]*T` of a defined scalar has a helper of its own, which boxes
        // each element as a `*T` (`pkg::add_stringify`).
        if self.is_scalar_defined_ptr(elem) {
            let helper = format!("$stringifyAll_ptr_{base}");
            return self.funcs.contains_key(&helper).then_some(helper);
        }
        let helper = format!("$stringifyAll_{base}");
        if !self.funcs.contains_key(&helper) {
            return None;
        }
        // The helper sends each element through `$stringify`, whose cases
        // follow Go's method sets exactly — a struct's and a defined scalar's
        // `T` and `*T` apart. Any other type has one tag for a value and a
        // pointer, so a value element of it uses a method only when the value
        // receiver declares one.
        let has = |m: &str| self.methods.contains_key(&(base.clone(), m.to_string()));
        let on_value = ["String", "Error"].iter().any(|m| {
            self.value_recv_methods
                .contains(&(base.clone(), m.to_string()))
        });
        let applies = self.structs.contains(&base)
            || elem.starts_with('*')
            || on_value
            || !(has("String") || has("Error"));
        applies.then_some(helper)
    }

    /// `fmt`'s display copy of map `m` ([`host::GMAP_SHOWN`]): its keys and
    /// values, each side sent through its `$stringifyAll_T` helper when it has
    /// one, beside the map itself.
    fn emit_map_shown(
        &mut self,
        m: &Expr,
        keys: Option<String>,
        vals: Option<String>,
        line: u32,
    ) -> Result<(), String> {
        let tmp = format!("$mshow{}", self.temp_counter);
        self.temp_counter += 1;
        self.expr(m)?;
        self.types.insert(tmp.clone(), NumType::Unknown);
        self.emit_set(&tmp, line);
        self.emit_get(&tmp, line);
        for (side, helper) in [(host::GMAP_KEYS, keys), (host::GMAP_VALS, vals)] {
            self.emit_get(&tmp, line);
            self.b.emit(Op::CallBuiltin(side, 1), line);
            if let Some(helper) = helper {
                let part = format!("$mpart{}", self.temp_counter);
                self.temp_counter += 1;
                self.types.insert(part.clone(), NumType::Unknown);
                self.emit_set(&part, line);
                self.call(&Expr::Ident(helper), &[Expr::Ident(part)], false, line)?;
            }
        }
        self.b.emit(Op::CallBuiltin(host::GMAP_SHOWN, 3), line);
        Ok(())
    }

    /// The function type a `fmt` operand is statically known to have, for
    /// `%T`: a closure carries no signature at run time, so without the tag
    /// every function value would print as `func()`.
    fn func_box_spec(&self, e: &Expr) -> Option<String> {
        let ty = self.type_name(e);
        func_sig(&ty).is_some().then_some(ty)
    }

    /// Box the value just emitted for `e` as an interface value when its static
    /// type is a defined one (`type Celsius float64`).
    ///
    /// A defined type is represented exactly like its base, so outside an
    /// interface it costs nothing — but an interface value is a (type, value)
    /// pair, and the type is what dynamic dispatch, a type switch, an
    /// assertion, `==` and `%T` all read. Stored bare, a `Celsius` in an
    /// `any` was an `int`: its methods were unreachable (`s.String()` answered
    /// nil), `case Celsius:` never matched and `fmt` never called `String()`.
    /// The box is [`host::HostObj::Named`], the same tag `fmt` arguments carry;
    /// every place a value leaves an interface for a concrete type unwraps it
    /// ([`host::GUNNAME`]).
    ///
    /// A pointer to a basic type (`*int64`, `*string`, `*[]byte`) is boxed with
    /// its type too: it is a cell at run time, which says nothing of the width
    /// or kind it points at, so `case *int64:` could not be told from `case
    /// *int:` — the type switch `fmt.Sscan` dispatches its operands on. So is a
    /// pointer to a defined scalar type (`&c` of a `Celsius`): its static type
    /// names only the pointee, and boxed as `Celsius` it printed `%T` as
    /// `main.Celsius`, missed `case *Celsius:`, and handed value methods the
    /// cell instead of the value. Its tag is `*Celsius`, whose method set is
    /// Go's for `*T`.
    fn emit_iface_box(&mut self, e: &Expr, line: u32) {
        let ty = self.type_name(e);
        // A value of a type parameter's type is boxed as whatever the call
        // bound the parameter to.
        if self.cur_tparams.contains(&ty) && self.static_ptr_ty(e).is_none() {
            self.emit_get(&format!("$T_{ty}"), line);
            self.b.emit(Op::CallBuiltin(host::GNAMED_BOX, 2), line);
            return;
        }
        let ptr_tag = self.static_ptr_ty(e).and_then(|t| {
            let composite = t.strip_prefix('*').is_some_and(is_composite_ty);
            match basic_ptr_tag(&t) {
                Some(tag) => Some(tag),
                None if composite => Some(canonical_ty(&t)),
                None => self.is_defined_ptr(&t).then_some(t),
            }
        });
        // Any other pointer names its own type at run time unless it is nil:
        // an interface holding a nil `*T` still holds a `*T`.
        if let (None, Some(t)) = (&ptr_tag, self.static_ptr_ty(e)) {
            let c = self.b.add_constant(Value::str(t));
            self.b.emit(Op::LoadConst(c), line);
            self.b.emit(Op::CallBuiltin(host::GNIL_BOX, 2), line);
            return;
        }
        let tag = match ptr_tag {
            Some(tag) => tag,
            None if self.defined_types.contains_key(&ty) => ty,
            None => match self.plain_iface_tag(e, &ty) {
                Some(tag) => tag,
                None => return,
            },
        };
        let c = self.b.add_constant(Value::str(tag));
        self.b.emit(Op::LoadConst(c), line);
        self.b.emit(Op::CallBuiltin(host::GNAMED_BOX, 2), line);
    }

    /// The interface tag of a value whose run-time representation does not name
    /// its type: a sized or unsigned integer and a `float32` are a bare number,
    /// and a slice, map, func or channel does not record its element or
    /// signature types. `None` for a value that names itself (`int`, `string`,
    /// a struct), a pointer, or an expression of unknown type.
    fn plain_iface_tag(&self, e: &Expr, ty: &str) -> Option<String> {
        if self.is_nil_literal(e) || self.static_ptr_ty(e).is_some() {
            return None;
        }
        if matches!(e, Expr::Rune(_)) {
            return Some("int32".to_string());
        }
        let ty = match ty {
            "" => self.sized_int_ty(e).or_else(|| self.u64_ty(e)),
            _ => Some(ty.to_string()),
        }?;
        let names_itself = matches!(ty.as_str(), "int" | "float64" | "string" | "bool" | "func")
            || self.structs.contains(&ty)
            || self.is_iface_ty(&ty)
            || self.mentions_tparam(&ty);
        if names_itself || !(is_conversion_type(&ty) || is_composite_ty(&ty)) {
            return None;
        }
        Some(canonical_ty(&ty))
    }

    /// Whether the written type `ty` names a type parameter of the function
    /// being compiled.
    fn mentions_tparam(&self, ty: &str) -> bool {
        !self.cur_tparams.is_empty()
            && ty
                .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '.')
                .any(|w| self.cur_tparams.iter().any(|t| t == w))
    }

    /// Whether `ty` is a pointer to any defined non-struct type (`*Celsius`,
    /// `*IntHeap` for `type IntHeap []int`). Entering an interface it is boxed
    /// as `*T` around the pointer itself, so `*T` and `T` are distinct dynamic
    /// types, an assertion back to `*T` yields the same pointer, and a value
    /// method called through the box reads the pointee.
    fn is_defined_ptr(&self, ty: &str) -> bool {
        ty.strip_prefix('*')
            .is_some_and(|p| self.defined_types.contains_key(p) && !self.structs.contains(p))
    }

    /// Whether `ty` is a pointer to a defined type over a scalar (`*Celsius`
    /// for `type Celsius float64`): a pointer that carries its own `*T`
    /// interface tag ([`Self::emit_iface_box`], [`Self::runtime_tag`]).
    fn is_scalar_defined_ptr(&self, ty: &str) -> bool {
        ty.strip_prefix('*').is_some_and(|p| {
            self.defined_types.contains_key(p) && !self.structs.contains(p) && self.is_scalar_ty(p)
        })
    }

    /// The array length of `(*[N]T)(x)` when `x` is a slice rather than a
    /// pointer already.
    fn slice_to_array_ptr(&self, ty: &str, x: &Expr) -> Option<usize> {
        let n = array_len_of(&self.underlying(&base_type(ty)))?;
        let from_slice = self.static_ptr_ty(x).is_none()
            && self.underlying(&self.type_name(x)).starts_with("[]");
        from_slice.then_some(n)
    }

    /// Whether `e` is itself a pointer.
    fn is_struct_ptr(&self, e: &Expr) -> bool {
        self.static_ptr_ty(e).is_some()
    }

    /// The type `&rhs` points at. `new(T)` of a basic `T` is parsed as `&` of
    /// the zero literal, which names no type, so a bare literal takes its
    /// default type (`new(int)` is a `*int`).
    fn pointee_ty(&self, rhs: &Expr) -> String {
        match rhs {
            Expr::Int(_) => "int".to_string(),
            Expr::Rune(_) => "int32".to_string(),
            Expr::Float(..) => "float64".to_string(),
            Expr::Bool(_) => "bool".to_string(),
            // `&p` of a `*T` is a `**T`.
            _ => self
                .static_ptr_ty(rhs)
                .unwrap_or_else(|| self.type_name(rhs)),
        }
    }

    /// The pointer type `e` is statically known to have — `&x`, a local or
    /// parameter declared or bound as a pointer, a call returning one — as
    /// written (`*int64`). [`Self::type_name`] names only the pointee.
    fn static_ptr_ty(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Unary {
                op: UnOp::Addr,
                rhs,
            } => Some(format!("*{}", self.pointee_ty(rhs))),
            // `*p` of a `**T` is itself a pointer.
            Expr::Unary {
                op: UnOp::Deref,
                rhs,
            } => self
                .static_ptr_ty(rhs)
                .and_then(|t| t.strip_prefix('*').map(str::to_string))
                .filter(|t| t.starts_with('*')),
            Expr::Ident(n) => self.ptr_types.get(n).cloned(),
            // `x.(*T)`, and the comma-ok form's value.
            Expr::TypeAssert { ty, .. } => Some(ty.clone()).filter(|t| t.starts_with('*')),
            Expr::Call { func, args, .. } if matches!(&**func, Expr::Ident(n) if n == "$new") => {
                args.first().map(|a| format!("*{}", self.pointee_ty(a)))
            }
            Expr::Call { .. } => self
                .call_result_types(e)
                .first()
                .filter(|t| t.starts_with('*'))
                .cloned(),
            // An element of a `[]*T` / `map[K]*T`, or a field declared `*T`.
            Expr::Index { recv, .. } => self.elem_ty_of(recv).filter(|t| t.starts_with('*')),
            Expr::Selector { recv, field } => {
                Some(self.field_ty(recv, field)).filter(|t| t.starts_with('*'))
            }
            _ => None,
        }
    }

    /// Whether `e`'s static Go type is `float32`.
    ///
    /// It is the one float width whose arithmetic differs from the `f64` the
    /// value model holds, and — unlike the narrow integer types — it cannot be
    /// fixed by rounding the `f64` result afterwards, because that rounds twice.
    /// So the whole operation has to be done in `f32`, which is what this
    /// predicate selects. Go's untyped constants take the other operand's type,
    /// so one `float32` operand anywhere makes the expression `float32`.
    fn is_f32(&self, e: &Expr) -> bool {
        if self.type_name(e) == "float32" {
            return true;
        }
        match e {
            Expr::Unary { op: UnOp::Neg, rhs } => self.is_f32(rhs),
            Expr::Binary { op, lhs, rhs } if str_compare_op(*op).is_none() => {
                self.is_f32(lhs) || self.is_f32(rhs)
            }
            // The conversion `float32(x)` names its own type.
            Expr::Call { func, args, .. } => {
                args.len() == 1 && matches!(func.as_ref(), Expr::Ident(n) if n == "float32")
            }
            Expr::Index { recv, .. } => self.elem_ty_of(recv).as_deref() == Some("float32"),
            _ => false,
        }
    }

    /// The unsigned 64-bit Go type `e` statically has (`uint64`, `uint` or
    /// `uintptr`), or `None`.
    ///
    /// These three share `Value::Int`'s 64-bit two's-complement bit pattern, so
    /// unlike the narrow widths they need no wrapping. What they need is the
    /// operations that read the sign bit — `/`, `%`, `>>`, the ordered
    /// comparisons, the conversion to a float, and display — done unsigned.
    /// The traversal mirrors [`Self::sized_int_ty`]: Go's untyped constants take
    /// the type of the other operand, so one unsigned operand fixes the whole
    /// expression, and a shift takes its type from the left operand alone.
    fn u64_ty(&self, e: &Expr) -> Option<String> {
        // `f / (1 << 63)`: the constant is above `int64`, the expression a float.
        if self.infer(e) == NumType::Float {
            return None;
        }
        // A defined type over `uint64` (`type xorshift uint64`) computes as
        // its base, so it answers with the underlying type.
        let named = |t: &str| {
            let u = self.underlying(t);
            is_uint64_ty(&u).then_some(u)
        };
        if let Some(t) = named(&base_type(&self.type_name(e))) {
            return Some(t);
        }
        match e {
            Expr::Ident(n) => self.decl_types.get(n).and_then(|t| named(&base_type(t))),
            Expr::Unary {
                op: UnOp::Neg | UnOp::BitNot,
                rhs,
            } => self.u64_ty(rhs),
            Expr::Binary {
                op: BinOp::Shl | BinOp::Shr,
                lhs,
                ..
            } => self.u64_ty(lhs),
            Expr::Binary { op, lhs, rhs } if str_compare_op(*op).is_none() => {
                self.u64_ty(lhs).or_else(|| self.u64_ty(rhs))
            }
            Expr::Call { func, .. } => match func.as_ref() {
                // A conversion `uint64(x)` names its own type.
                Expr::Ident(n) if named(n).is_some() => named(n),
                Expr::Ident(n) => self
                    .funcs
                    .get(n)
                    .and_then(|s| named(&base_type(&s.result_ty))),
                _ => None,
            },
            // A slice/map element takes its type from the container's.
            Expr::Index { recv, .. } => self.elem_ty_of(recv).and_then(|t| named(&base_type(&t))),
            _ => None,
        }
    }

    /// The element type of a channel-valued expression, or `""` when go-rs never
    /// recorded one (a channel reached through an untyped binding). The zero of
    /// an unknown type is `emit_zero`'s default, which is what an untyped
    /// receive would have produced anyway.
    fn chan_elem_ty(&self, e: &Expr) -> String {
        let t = self.type_name(e);
        t.strip_prefix("chan ").unwrap_or_default().to_string()
    }

    /// Emit the zero value of a channel's element type. Unlike [`Self::emit_zero`]
    /// this also builds a struct type's zero (all fields at their own zero),
    /// which is what a receive from a closed `chan T` must yield for a struct `T`.
    fn emit_elem_zero(&mut self, ty: &str, line: u32) -> Result<(), String> {
        if self.structs.contains(ty) {
            return self.struct_lit(ty, &[]);
        }
        self.emit_zero(ty, line);
        Ok(())
    }

    /// Emit one channel receive: `Op::ChanRecv`, then map the drained-closed
    /// sentinel to the element type's zero so it never reaches a Go value.
    /// The received value is left on the stack.
    fn emit_recv(&mut self, chan: &Expr, line: u32) -> Result<(), String> {
        let elem = self.chan_elem_ty(chan);
        self.expr(chan)?;
        self.b.emit(Op::ChanRecv, line);
        self.emit_elem_zero(&elem, line)?;
        self.b.emit(Op::CallBuiltin(host::GCHAN_VAL, 2), line);
        Ok(())
    }

    /// Whether `e`'s static Go type is one of the unsigned 64-bit types.
    fn is_u64(&self, e: &Expr) -> bool {
        self.u64_ty(e).is_some()
    }

    /// How a `fmt` argument's unsigned 64-bit integers should be tagged, read
    /// exactly as [`Self::f32_box_spec`] reads its own: `Some(("", ty))` tags the
    /// value or each element of a container, `Some(("x,y", ty))` names the
    /// unsigned fields of a struct operand.
    fn u64_box_spec(&self, e: &Expr) -> Option<(String, String)> {
        if let Some(ty) = self.u64_ty(e) {
            return Some((String::new(), ty));
        }
        let elem = self
            .elem_ty_of(e)
            .map(|t| base_type(&t).to_string())
            .unwrap_or_else(|| base_type(&self.type_name(e)).to_string());
        if is_uint64_ty(&elem) {
            return Some((String::new(), elem));
        }
        let fields = self.struct_fields.get(&elem)?;
        let unsigned: Vec<&(String, String)> = fields
            .iter()
            .filter(|(_, ft)| is_uint64_ty(&base_type(ft)))
            .collect();
        let ty = unsigned.first()?.1.clone();
        let spec = unsigned
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(",");
        Some((spec, base_type(&ty).to_string()))
    }

    /// Emit `op` as a single unsigned 64-bit operation when the expression is
    /// statically unsigned and the operator reads the sign bit, and report
    /// whether it did (the caller emits the ordinary native op otherwise).
    /// `+ - * << & | ^ &^` are sign-agnostic in two's complement and never come
    /// through here.
    fn emit_u64_arith(&mut self, op: BinOp, is_u64: bool, line: u32) -> bool {
        let Some(code) = u64_op_code(op).filter(|_| is_u64) else {
            return false;
        };
        self.b.emit(Op::LoadInt(code), line);
        self.b.emit(Op::CallBuiltin(host::GU64_ARITH, 3), line);
        if matches!(op, BinOp::Div | BinOp::Mod) {
            self.emit_panic_check(line);
        }
        true
    }

    /// The defined type a `fmt` argument should be tagged with, or `None` when
    /// its static type is not one. A pointer to a defined type is tagged `*T`,
    /// as it is entering any interface ([`Self::emit_iface_box`]).
    fn named_box_spec(&self, e: &Expr) -> Option<String> {
        if let Some(t) = self.static_ptr_ty(e).filter(|t| self.is_defined_ptr(t)) {
            return Some(t);
        }
        // Arithmetic on a defined type keeps it — `Weekday(3) + 1` is a
        // `Weekday` — so a binary operator reports whichever side names one.
        if let Expr::Binary { lhs, rhs, .. } = e {
            return self
                .named_box_spec(lhs)
                .or_else(|| self.named_box_spec(rhs));
        }
        // `-Weekday(3)` and `^n` keep the operand's type the same way.
        if let Expr::Unary {
            op: UnOp::Neg | UnOp::BitNot,
            rhs,
        } = e
        {
            return self.named_box_spec(rhs);
        }
        // A method's declared result type, which no other static-type path
        // reaches: `Weekday(3).next()` is a `Weekday`.
        if let Expr::Call { func, .. } = e {
            if let Expr::Selector { recv, field } = func.as_ref() {
                let key = (self.type_name(recv), field.clone());
                if let Some(rt) = self.method_result_ty.get(&key) {
                    let rt = rt.trim_start_matches('*');
                    if self.defined_types.contains_key(rt) {
                        return Some(rt.to_string());
                    }
                }
            }
        }
        let ty = self.type_name(e);
        let ty = ty.trim_start_matches('*');
        if self.defined_types.contains_key(ty) {
            return Some(ty.to_string());
        }
        // A container whose written type *mentions* a defined type is named by
        // it too — `map[myStr]myInt` prints as `map[main.myStr]main.myInt`. Only
        // the map case needs this: a slice already carries its element type
        // through [`Self::elem_tag_spec`].
        // A map of interface values is named the same way: its pairs cannot
        // describe a type whose values differ from one another, and a nil value
        // in it is written `interface {}(nil)` by `%#v`.
        let mentions_defined = ty
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| {
                self.defined_types.contains_key(w) || matches!(w, "any" | "interface" | "error")
            });
        (mentions_defined && ty.starts_with("map[")).then(|| ty.to_string())
    }

    /// The sized integer type a `fmt` argument should be tagged with so `%T`
    /// names its width, or `None` when its static type is not one.
    ///
    /// `int8`, `int16`, `int32`/`rune`, `int64`, `uint8`/`byte`, `uint16` and
    /// `uint32` are all a plain `Value::Int` at run time, so without the tag
    /// every one of them answers `%T` with `int`. The traversal mirrors
    /// [`Self::u64_ty`] — the same expression forms carry a width — and the tag
    /// is applied only where [`Self::named_box_spec`] found no defined type,
    /// because a `type myByte byte` is `main.myByte` to `%T`, not `uint8`.
    fn sized_int_box_spec(&self, e: &Expr) -> Option<String> {
        let named = |t: &str| is_sized_int_ty(t).then(|| t.to_string());
        // `&h` of a sized integer is a pointer, tagged as one (`*uint8`) the
        // way it is entering an interface ([`Self::emit_iface_box`]) — not
        // the `uint8` that [`Self::type_name`], naming only the pointee, says.
        if let Expr::Unary {
            op: UnOp::Addr,
            rhs,
        } = e
        {
            return named(&base_type(&self.type_name(rhs)))
                .and_then(|t| basic_ptr_tag(&format!("*{t}")));
        }
        let ty = base_type(&self.type_name(e));
        if let Some(t) = named(&ty) {
            return Some(t);
        }
        // A map object stores no written type — `%T` describes it from the
        // key/value pairs it holds, which cannot tell a `uint8` value from an
        // `int` one. So a map whose written type mentions a sized integer
        // carries that type in whole, exactly as a map mentioning a defined type
        // does in [`Self::named_box_spec`]. A slice needs none of this: it
        // already carries its element type through [`Self::elem_tag_spec`].
        if ty.starts_with("map[")
            && ty
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(is_sized_int_ty)
        {
            return Some(ty);
        }
        match e {
            Expr::Ident(n) => self.decl_types.get(n).and_then(|t| named(&base_type(t))),
            // A width survives negation and complement.
            Expr::Unary {
                op: UnOp::Neg | UnOp::BitNot,
                rhs,
            } => self.sized_int_box_spec(rhs),
            // A shift takes its type from the shifted operand, never the count.
            Expr::Binary {
                op: BinOp::Shl | BinOp::Shr,
                lhs,
                ..
            } => self.sized_int_box_spec(lhs),
            // Any other arithmetic operator requires both operands to already
            // have the same type, so whichever side names a width names the
            // result's. Comparisons yield a `bool` and are excluded.
            Expr::Binary { op, lhs, rhs }
                if !matches!(
                    op,
                    BinOp::Eq
                        | BinOp::Ne
                        | BinOp::Lt
                        | BinOp::Gt
                        | BinOp::Le
                        | BinOp::Ge
                        | BinOp::And
                        | BinOp::Or
                ) =>
            {
                self.sized_int_box_spec(lhs)
                    .or_else(|| self.sized_int_box_spec(rhs))
            }
            Expr::Call { func, .. } => match func.as_ref() {
                // A conversion `int8(x)` names its own type.
                Expr::Ident(n) if is_sized_int_ty(n) => Some(n.clone()),
                Expr::Ident(n) => self
                    .funcs
                    .get(n)
                    .and_then(|s| named(&base_type(&s.result_ty))),
                _ => None,
            },
            // A slice/map element takes its type from the container's.
            Expr::Index { recv, .. } => self.elem_ty_of(recv).and_then(|t| named(&base_type(&t))),
            _ => None,
        }
    }

    /// The written type a `fmt` argument's slices should be tagged with, or
    /// `None` when the operand is not a container the compiler has a static type
    /// for. Only containers need the tag: it exists so the formatter can tell a
    /// `[]byte` (text under `%s`/`%q`/`%x`) from a `[]int` (which those verbs
    /// distribute over), and an operand with no static type is left untagged,
    /// where the guess from the element values stands in.
    fn elem_tag_spec(&self, e: &Expr) -> Option<String> {
        let ty = self.type_name(e);
        let ty = ty.trim_start_matches('*');
        (ty.starts_with("[]") || ty.starts_with("map[") || array_elem_ty(ty).is_some())
            .then(|| ty.to_string())
    }

    /// How a `fmt` argument's `float32`s should be tagged, or `None` when it has
    /// none. `Some("")` tags the value (or each element of a `[]float32` /
    /// `map[K]float32`); `Some("x,y")` names the `float32` fields of a struct
    /// operand, which `fmt` renders inline and so must tag one level down.
    fn f32_box_spec(&self, e: &Expr) -> Option<String> {
        if self.is_f32(e) {
            return Some(String::new());
        }
        // A container operand is tagged through its element type; anything else
        // through its own.
        let elem = self
            .elem_ty_of(e)
            .unwrap_or_else(|| base_type(&self.type_name(e)));
        if elem == "float32" {
            return Some(String::new());
        }
        let spec = self
            .struct_fields
            .get(&elem)?
            .iter()
            .filter(|(_, ft)| base_type(ft) == "float32")
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(",");
        (!spec.is_empty()).then_some(spec)
    }

    /// Round the value on the stack to 32-bit float width, when `apply`.
    fn emit_f32_round(&mut self, apply: bool) {
        if !apply {
            return;
        }
        let c = self.b.add_constant(Value::str("float32"));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(host::GCONV, 2), 0);
    }

    /// Emit `op` as a single 32-bit-wide float operation when either operand is
    /// statically `float32`, and report whether it did (the caller emits the
    /// ordinary native arithmetic otherwise).
    fn emit_f32_arith(&mut self, op: BinOp, is_f32: bool, line: u32) -> bool {
        let Some(code) = f32_op_code(op).filter(|_| is_f32) else {
            return false;
        };
        self.b.emit(Op::LoadInt(code), line);
        self.b.emit(Op::CallBuiltin(host::GF32_ARITH, 3), line);
        true
    }

    /// Wrap the integer on the stack to `ty`'s declared width — Go's fixed-width
    /// arithmetic, where `int8(127) + 1` is `-128` rather than `128`.
    ///
    /// Signed: shift left to put the type's sign bit in bit 63, then shift
    /// arithmetically back, which discards the high bits and sign-extends.
    /// Unsigned: mask the high bits off. Both are ordinary ops the interpreter,
    /// the tracing JIT and the AOT backend all lower natively, and both are
    /// emitted per site, so widths mix freely inside one chunk. Emits nothing for
    /// a 64-bit type, whose wrapping `Value::Int` already is.
    fn emit_narrow(&mut self, ty: &str, line: u32) {
        let Some((bits, signed)) = int_width(ty) else {
            return;
        };
        if signed {
            let shift = 64 - bits as i64;
            self.b.emit(Op::LoadInt(shift), line);
            self.b.emit(Op::Shl, line);
            self.b.emit(Op::LoadInt(shift), line);
            self.b.emit(Op::Shr, line);
        } else {
            self.b.emit(Op::LoadInt((1i64 << bits) - 1), line);
            self.b.emit(Op::BitAnd, line);
        }
    }

    /// The narrower-than-64-bit integer type an arithmetic expression produces,
    /// if any. Go's untyped constants take the type of the other operand, so one
    /// sized operand anywhere fixes the whole expression's width; a shift takes
    /// its type from the left operand alone (the count has its own).
    fn sized_int_ty(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Ident(n) => self.decl_types.get(n).and_then(|t| self.sized_under(t)),
            // `*p += n` wraps at the pointee's width.
            Expr::Unary {
                op: UnOp::Deref,
                rhs,
            } => self.sized_under(&base_type(&self.type_name(rhs))),
            Expr::Unary {
                op: UnOp::Neg | UnOp::BitNot,
                rhs,
            } => self.sized_int_ty(rhs),
            Expr::Binary {
                op: BinOp::Shl | BinOp::Shr,
                lhs,
                ..
            } => self.sized_int_ty(lhs),
            Expr::Binary { op, lhs, rhs } if str_compare_op(*op).is_none() => {
                self.sized_int_ty(lhs).or_else(|| self.sized_int_ty(rhs))
            }
            Expr::Call { func, .. } => match func.as_ref() {
                // A conversion `int8(x)` names its own type.
                Expr::Ident(n) if self.sized_under(n).is_some() => self.sized_under(n),
                Expr::Ident(n) => self
                    .funcs
                    .get(n)
                    .map(|s| base_type(&s.result_ty))
                    .and_then(|t| self.sized_under(&t)),
                _ => None,
            },
            Expr::Selector { .. } | Expr::TypeAssert { .. } => {
                let t = self.type_name(e);
                self.sized_under(&t)
            }
            // A string element is a byte.
            Expr::Index { recv, .. } if self.is_string_expr(recv) => Some("uint8".to_string()),
            // A slice element takes its width from the slice's element type.
            Expr::Index { recv, .. } => self.elem_ty_of(recv).and_then(|t| self.sized_under(&t)),
            _ => None,
        }
    }

    /// The sized integer type `ty` computes as, following a defined type to its
    /// base: `type B uint8` wraps at 8 bits like `uint8` does.
    fn sized_under(&self, ty: &str) -> Option<String> {
        let u = self.underlying(ty);
        int_width(&u).map(|_| u)
    }

    /// The written element type of a slice-valued expression, when go-rs recorded
    /// one — how `xs[i] += n` learns the width to wrap at.
    fn elem_ty_of(&self, e: &Expr) -> Option<String> {
        match e {
            Expr::Ident(n) => self
                .decl_types
                .get(n)
                .and_then(|t| elem_of_type(&self.underlying(t))),
            Expr::SliceLit { elem_ty, .. } => Some(elem_ty.clone()),
            Expr::MapLit { val_ty, .. } => Some(val_ty.clone()),
            Expr::Make {
                is_map, elem_ty, ..
            } => {
                if *is_map {
                    elem_of_type(elem_ty)
                } else {
                    Some(elem_ty.clone())
                }
            }
            _ => elem_of_type(&self.underlying(&self.type_name(e))),
        }
    }

    /// Emit an arithmetic op for two already-pushed operands, appending
    /// `TruncInt` for integer division (Go truncates `int / int` toward zero).
    /// `rhs_const` is the right operand when it is an integer literal: a
    /// provably-nonzero divisor lets integer `/`/`%` use the native ops the
    /// JIT/AOT keep in registers, and a shift count below 64 needs no guard.
    fn emit_arith(&mut self, op: BinOp, l: NumType, r: NumType, rhs_const: Option<i64>, line: u32) {
        let safe_div = rhs_const.is_some_and(|n| n != 0);
        let small_shift = rhs_const.is_some_and(|n| (0..64).contains(&n));
        match op {
            BinOp::Add => {
                self.b.emit(Op::Add, line);
            }
            BinOp::Sub => {
                self.b.emit(Op::Sub, line);
            }
            BinOp::Mul => {
                self.b.emit(Op::Mul, line);
            }
            // `%` is integer-only in Go. With a provably-nonzero constant divisor
            // (`i % 7`), emit the native `Op::Mod` — an integer op the JIT and AOT
            // lower to a register `srem`, keeping a hot loop entirely in registers
            // (~2 orders of magnitude faster). Otherwise route through GIMOD so a
            // zero divisor raises a panic (recoverable under `recover`, else it
            // aborts like Go).
            BinOp::Mod => {
                if safe_div {
                    self.b.emit(Op::Mod, line);
                } else {
                    self.b.emit(Op::CallBuiltin(host::GIMOD, 2), line);
                    self.emit_panic_check(line);
                }
            }
            BinOp::Div => {
                if l == NumType::Int && r == NumType::Int {
                    if safe_div {
                        // Native float divide + truncate toward zero — both scalar
                        // ops the JIT/AOT keep in registers (divisor is nonzero).
                        self.b.emit(Op::Div, line);
                        self.b.emit(Op::TruncInt, line);
                    } else {
                        // Truncating integer division that panics on a zero
                        // divisor (recoverable / aborting to match Go).
                        self.b.emit(Op::CallBuiltin(host::GIDIV, 2), line);
                        self.emit_panic_check(line);
                    }
                } else if l == NumType::Float || r == NumType::Float {
                    // Float division: `x / 0.0` yields ±Inf like Go, no panic.
                    // fusevm's `Op::Div` returns `Undef` for a zero divisor, so
                    // only a provably-nonzero constant divisor can use it (and
                    // keep the JIT/AOT register lowering); everything else goes
                    // through the IEEE builtin.
                    if safe_div {
                        self.b.emit(Op::Div, line);
                    } else {
                        self.b.emit(Op::CallBuiltin(host::GFDIV, 2), line);
                    }
                } else {
                    // At least one operand's numeric category is unknown at
                    // compile time (indexing a slice/map, a method result, an
                    // `interface{}` value). Go picks integer vs float division
                    // from the static types; go-rs defers the same choice to the
                    // runtime representations rather than assuming float, which
                    // made `xs[0] / 2` yield `3.5` instead of `3`.
                    self.b.emit(Op::CallBuiltin(host::GDYNDIV, 2), line);
                    self.emit_panic_check(line);
                }
            }
            // Bitwise operators (integer-only in Go).
            BinOp::BitAnd => {
                self.b.emit(Op::BitAnd, line);
            }
            BinOp::BitOr => {
                self.b.emit(Op::BitOr, line);
            }
            BinOp::BitXor => {
                self.b.emit(Op::BitXor, line);
            }
            // `Op::Shl` / `Op::Shr` mask the count to six bits, so a variable
            // count of 64 or more would shift by `count & 63`. Go's shift by
            // the width or more is 0 (`<<`, and `>>` of a non-negative) or the
            // sign fill (`>>` of a negative). `m` is -1 exactly when the count
            // exceeds 63: `<<` masks the result with `^m`, `>>` saturates the
            // count to 63 with `count | m`.
            BinOp::Shl if small_shift => {
                self.b.emit(Op::Shl, line);
            }
            BinOp::Shr if small_shift => {
                self.b.emit(Op::Shr, line);
            }
            BinOp::Shl => {
                self.emit_shift_count_check(line);
                self.emit_shift_overflow_mask(line);
                self.b.emit(Op::BitNot, line);
                self.b.emit(Op::Rot, line);
                self.b.emit(Op::Rot, line);
                self.b.emit(Op::Shl, line);
                self.b.emit(Op::BitAnd, line);
            }
            BinOp::Shr => {
                self.emit_shift_count_check(line);
                self.emit_shift_overflow_mask(line);
                self.b.emit(Op::BitOr, line);
                self.b.emit(Op::Shr, line);
            }
            // `a &^ b` (bit clear) is `a & (^b)`.
            BinOp::AndNot => {
                self.b.emit(Op::BitNot, line);
                self.b.emit(Op::BitAnd, line);
            }
            other => unreachable!("emit_arith on non-arithmetic op {other:?}"),
        };
    }

    /// A negative shift count panics (`negative shift amount`). With `[value,
    /// count]` on the stack the count is checked and left in place.
    fn emit_shift_count_check(&mut self, line: u32) {
        self.b.emit(Op::CallBuiltin(host::GSHIFT_COUNT, 1), line);
        self.emit_panic_check(line);
    }

    /// With `[value, count]` on the stack, leave `[value, count, m]` where `m`
    /// is `(63 - count) >> 63`: -1 when `count > 63`, else 0.
    fn emit_shift_overflow_mask(&mut self, line: u32) {
        self.b.emit(Op::Dup, line);
        self.b.emit(Op::LoadInt(63), line);
        self.b.emit(Op::Swap, line);
        self.b.emit(Op::Sub, line);
        self.b.emit(Op::LoadInt(63), line);
        self.b.emit(Op::Shr, line);
    }

    fn call(&mut self, func: &Expr, args: &[Expr], spread: bool, line: u32) -> Result<(), String> {
        let mark = self.addr_writebacks.len();
        self.call_depth += 1;
        let r = self.call_inner(func, args, spread, line);
        self.call_depth -= 1;
        let pending = self.addr_writebacks.split_off(mark);
        r?;
        for (target, ptr) in pending {
            self.emit_reload(&target, &ptr, line)?;
        }
        Ok(())
    }

    /// `target = *ptr` — reload a slice or map variable through a pointer to
    /// it that a callee or a `*p = v` may have retargeted.
    fn emit_reload(&mut self, target: &Expr, ptr: &str, line: u32) -> Result<(), String> {
        let back = format!("$reload{}", self.temp_counter);
        self.temp_counter += 1;
        self.emit_get(ptr, line);
        self.b.emit(Op::CallBuiltin(host::GDEREF, 1), line);
        self.types.insert(back.clone(), NumType::Unknown);
        let ty = self.type_name(target);
        self.decl_types.insert(back.clone(), ty);
        self.emit_set(&back, line);
        self.assign(target, AssignOp::Set, &Expr::Ident(back), line)
    }

    /// [`fold_untyped_int`] with a name resolving to a package-level untyped
    /// constant only where no local or captured variable shadows it.
    fn untyped_int_const(&self, e: &Expr) -> Option<i128> {
        fold_untyped_int(e, &|n| {
            let local = self.scope_has(n) || self.active_captures.contains_key(n);
            (!local).then(|| self.const_ints.get(n).copied()).flatten()
        })
    }

    /// Go's constant-overflow check on a declaration: a constant initializer
    /// must fit the declared integer type, and one given to `x := …` takes
    /// `int`, so it must fit `int64`. (`var x = …` is left alone: a `const`
    /// lowers to the same statement, and an untyped constant may exceed `int`.)
    fn check_const_decl(&self, s: &Stmt) -> Result<(), String> {
        let (decls, line): (Vec<(Option<&String>, &Expr)>, u32) = match s {
            Stmt::Var {
                ty: Some(ty),
                init: Some(e),
                line,
                ..
            } => (vec![(Some(ty), e)], *line),
            Stmt::Short {
                names,
                values,
                line,
            } if names.len() == values.len() => (values.iter().map(|v| (None, v)).collect(), *line),
            _ => return Ok(()),
        };
        for (ty, e) in decls {
            let ty = ty.map_or("int".to_string(), |t| self.underlying(t));
            let (Some((lo, hi)), Some(v)) = (int_type_range(&ty), self.untyped_int_const(e)) else {
                continue;
            };
            if v < lo || v > hi {
                return Err(format!(
                    "go-rs: cannot use {v} (untyped int constant) as {ty} value (overflows) (line {line})"
                ));
            }
        }
        Ok(())
    }

    /// Keep [`Self::ptr_aliases`] current: a declaration or plain assignment of
    /// `p` forgets what `p` addressed, and records `x` when the value is `&x`.
    fn track_ptr_alias(&mut self, s: &Stmt) {
        let (name, value) = match s {
            Stmt::Short { names, values, .. } => {
                for n in names {
                    self.ptr_aliases.remove(n);
                }
                match (names.as_slice(), values.as_slice()) {
                    ([n], [v]) => (n, Some(v)),
                    _ => return,
                }
            }
            Stmt::Var { name, init, .. } => (name, init.as_ref()),
            Stmt::Assign {
                target: Expr::Ident(name),
                op,
                value,
                ..
            } => (name, (*op == AssignOp::Set).then_some(value)),
            _ => return,
        };
        self.ptr_aliases.remove(name);
        if let Some(x) = value.and_then(|v| self.rebindable_addr(v)).cloned() {
            self.ptr_aliases.insert(name.clone(), x);
        }
    }

    /// `x` when `e` is `&x` with `x` a slice or map variable that has no cell of
    /// its own ([`Self::is_addr_cell`]): the pointer addresses the object `x`
    /// holds, so `x` is reloaded once the pointee may have been rebound.
    fn rebindable_addr<'e>(&self, e: &'e Expr) -> Option<&'e Expr> {
        let Expr::Unary {
            op: UnOp::Addr,
            rhs,
        } = e
        else {
            return None;
        };
        let ty = self.underlying(&self.type_name(rhs));
        let celled = !matches!(&**rhs, Expr::Ident(n) if !self.is_addr_cell(n));
        (!celled && (ty.starts_with("[]") || ty.starts_with("map["))).then_some(&**rhs)
    }

    fn call_inner(
        &mut self,
        func: &Expr,
        args: &[Expr],
        spread: bool,
        line: u32,
    ) -> Result<(), String> {
        // `F[int](x)`: the callee is the plain name, its written type
        // arguments handed to the static call below.
        if let Expr::Instantiate { name, targs } = func {
            self.explicit_targs = Some(targs.clone());
            let r = self.call_inner(&Expr::Ident(name.clone()), args, spread, line);
            self.explicit_targs = None;
            return r;
        }
        // `new(expr)`: a pointer to a variable of its own holding the value.
        if let (Expr::Ident(n), [init]) = (func, args) {
            if n == "$new" {
                let ty = self.pointee_ty(init);
                self.emit_value(init)?;
                let mark = if self.is_struct_ptr(init) {
                    host::GCELL_NEW
                } else if self.structs.contains(&ty) {
                    host::GPTR_MARK
                } else if self.is_scalar_ty(&ty) || ty.is_empty() {
                    host::GCELL_NEW
                } else {
                    host::GPTR_TO
                };
                self.b.emit(Op::CallBuiltin(mark, 1), line);
                return Ok(());
            }
        }
        // `T(x)` where `T` is a type parameter: a conversion to whatever type
        // the call site resolved `T` to (the identity when it could not).
        if let Expr::Ident(n) = func {
            if args.len() == 1 && self.cur_tparams.contains(n) && !self.scope_has(n) {
                self.expr(&args[0])?;
                self.emit_get(&format!("$T_{n}"), line);
                self.b.emit(Op::CallBuiltin(host::GCONV, 2), line);
                return Ok(());
            }
        }
        // Multi-value spread: `f(g())` where `g` returns N>1 values passes them
        // as N arguments. Evaluate `g` into a tuple, extract each element into a
        // temporary, and recurse with those temporaries as the arguments.
        if args.len() == 1 && !spread {
            if let Some(n) = self.call_result_count(&args[0]) {
                if n >= 2 {
                    let expanded = self.spill_tuple(&args[0], n, line)?;
                    return self.call_inner(func, &expanded, false, line);
                }
            }
        }
        // An immediately-invoked function literal: `func(...){...}(args)`.
        if let Expr::FuncLit {
            params,
            body,
            variadic,
            results,
            result_names,
        } = func
        {
            let id = self.emit_funclit(params, body, *variadic, results, result_names);
            self.emit_closure_call(id, args, spread, line)?;
            return Ok(());
        }
        if let Expr::Selector { recv, field } = func {
            if let Expr::Ident(pkg) = recv.as_ref() {
                // `fmt.*` print family.
                if pkg == "fmt" {
                    // `fmt.Errorf` is Go source (`goroot/fmt_errors.go`), which
                    // reads the format for `%w` at run time. A literal format
                    // without one builds its `errors.New`-shaped error here.
                    if field == "Errorf" {
                        let plain = !spread
                            && matches!(args.first(), Some(Expr::Str(f))
                                if !operand_verbs(f).iter().any(|(_, v)| matches!(v, 'w' | '[')));
                        if !plain {
                            let errorf = Expr::Ident("fmt.errorf".to_string());
                            return self.call(&errorf, args, spread, line);
                        }
                        let msg = Expr::Call {
                            func: Box::new(Expr::Selector {
                                recv: Box::new(Expr::Ident("fmt".to_string())),
                                field: "Sprintf".to_string(),
                            }),
                            args: args.to_vec(),
                            spread,
                            line,
                        };
                        return self.expr(&Expr::Unary {
                            op: UnOp::Addr,
                            rhs: Box::new(Expr::StructLit {
                                type_name: "$errorString".to_string(),
                                fields: vec![(Some("s".to_string()), msg)],
                            }),
                        });
                    }
                    // `fmt.Fprint*(w, …)` is `w.Write([]byte(fmt.Sprint*(…)))`
                    // and nothing else. Both halves already exist — the
                    // formatting one as `Sprint*`, the writing one as an
                    // ordinary method call on whatever the program handed in —
                    // so writer-directed output needs no host support at all,
                    // only the rewrite. The result is `Write`'s own
                    // `(n int, err error)`, which is what Go's returns.
                    // `fmt.Append*(b, …)` is `append(b, fmt.Sprint*(…)...)`.
                    if let (Some(sprint), Some((b, rest))) = (
                        field.strip_prefix("Append").map(|k| format!("Sprint{k}")),
                        args.split_first(),
                    ) {
                        let text = Expr::Call {
                            func: Box::new(Expr::Selector {
                                recv: Box::new(Expr::Ident("fmt".to_string())),
                                field: sprint,
                            }),
                            args: rest.to_vec(),
                            spread,
                            line,
                        };
                        return self.call(
                            &Expr::Ident("append".to_string()),
                            &[b.clone(), text],
                            true,
                            line,
                        );
                    }
                    if let Some(sprint) = match field.as_str() {
                        "Fprintf" => Some("Sprintf"),
                        "Fprint" => Some("Sprint"),
                        "Fprintln" => Some("Sprintln"),
                        _ => None,
                    } {
                        let Some((w, rest)) = args.split_first() else {
                            return Err(format!(
                                "go-rs: `fmt.{field}` needs a writer (line {line})"
                            ));
                        };
                        let text = Expr::Call {
                            func: Box::new(Expr::Selector {
                                recv: Box::new(Expr::Ident("fmt".to_string())),
                                field: sprint.to_string(),
                            }),
                            args: rest.to_vec(),
                            spread,
                            line,
                        };
                        let bytes = Expr::Call {
                            func: Box::new(Expr::Ident("[]byte".to_string())),
                            args: vec![text],
                            spread: false,
                            line,
                        };
                        return self.call(
                            &Expr::Selector {
                                recv: Box::new(w.clone()),
                                field: "Write".to_string(),
                            },
                            &[bytes],
                            false,
                            line,
                        );
                    }
                    // Consumed here, so only the outermost call of an expression
                    // statement takes it: arguments are lowered below with the
                    // flag already cleared, and a print among them keeps its pair.
                    let discard = std::mem::take(&mut self.discard_print);
                    let id = match field.as_str() {
                        "Println" if discard => host::GPRINTLN,
                        "Print" if discard => host::GPRINT,
                        "Printf" if discard => host::GPRINTF,
                        "Println" => host::GPRINTLN_N,
                        "Print" => host::GPRINT_N,
                        "Printf" => host::GPRINTF_N,
                        "Sprintf" => host::GSPRINTF,
                        "Sprint" => host::GSPRINT,
                        "Sprintln" => host::GSPRINTLN,
                        _ => {
                            return Err(format!(
                                "go-rs: unsupported call `fmt.{field}` (line {line})"
                            ))
                        }
                    };
                    // A value implementing `error`/`Stringer` prints via its
                    // method; `$stringify` (synthesized when such a type exists)
                    // does that at runtime and passes other values through.
                    let has_stringify = self.funcs.contains_key("$stringify");
                    // `fmt.Printf(f, xs...)` — the last argument is a slice
                    // standing for the operands it holds, not an operand of its
                    // own. Its length is a run-time fact and `CallBuiltin`'s
                    // arity is a compile-time one, so it rides in under
                    // `GSPREAD` and `pop_args` expands it. The per-argument type
                    // tags below are skipped for it: they describe one written
                    // static type, and a spread slice is `[]any` whose elements
                    // each carry their own.
                    let last = args.len().saturating_sub(1);
                    // Go's `fmt` consults `String()` / `Error()` only under the
                    // verbs that print text — `%v %s %q %x %X`, not `%#v` —
                    // so `%d` of a `Stringer` enum prints its number. A literal
                    // format says which verb each operand gets; anything else
                    // (a computed format, an explicit `%[n]` index, `Print*`)
                    // takes the method, as `%v` would.
                    let verbs = match (field.as_str(), args.first()) {
                        ("Printf" | "Sprintf", Some(Expr::Str(f))) => {
                            let v = operand_verbs(f);
                            (!v.iter().any(|(_, c)| *c == '[')).then_some(v)
                        }
                        _ => None,
                    };
                    for (n, a) in args.iter().enumerate() {
                        if spread && n == last {
                            // Each element prints through its method under the
                            // verb it meets.
                            if has_stringify {
                                self.call(
                                    &Expr::Ident("$showAll".to_string()),
                                    std::slice::from_ref(a),
                                    false,
                                    line,
                                )?;
                            } else {
                                self.expr(a)?;
                            }
                            self.b.emit(Op::CallBuiltin(host::GSPREAD, 1), line);
                            continue;
                        }
                        let calls_methods = match (&verbs, n) {
                            (Some(_), 0) => false,
                            (Some(vs), n) => vs.get(n - 1).is_none_or(|(sharp, v)| {
                                !sharp && matches!(v, 'v' | 's' | 'q' | 'x' | 'X')
                            }),
                            (None, _) => true,
                        };
                        // A `[]T` / `[N]T` whose element type prints through a
                        // method is rendered element by element.
                        // A `map[K]V` whose keys or values print through a
                        // method: both sides rendered, the keys kept for sorting.
                        if has_stringify && calls_methods {
                            if let Some((keys, vals)) = self.stringify_map_helpers(a) {
                                self.emit_map_shown(a, keys, vals, line)?;
                                continue;
                            }
                        }
                        if has_stringify && calls_methods {
                            if let Some(helper) = self.stringify_all_helper(a) {
                                self.call(
                                    &Expr::Ident(helper),
                                    std::slice::from_ref(a),
                                    false,
                                    line,
                                )?;
                                continue;
                            }
                        }
                        if has_stringify && calls_methods {
                            // `Print` / `Sprint` space two operands unless one is
                            // of string kind, which the rendered text no longer
                            // says: keep the operand to mark it.
                            let print_spaced = matches!(field.as_str(), "Print" | "Sprint");
                            let operand = format!("$pt{n}_{}", self.temp_counter);
                            self.temp_counter += 1;
                            if print_spaced {
                                self.types.insert(operand.clone(), self.infer(a));
                                self.decl_types.insert(operand.clone(), self.type_name(a));
                                self.expr(a)?;
                                self.emit_set(&operand, line);
                            }
                            let shown = if print_spaced {
                                Expr::Ident(operand.clone())
                            } else {
                                a.clone()
                            };
                            self.call(
                                &Expr::Ident("$stringify".to_string()),
                                std::slice::from_ref(&shown),
                                false,
                                line,
                            )?;
                            if print_spaced {
                                self.emit_get(&operand, line);
                                self.b.emit(Op::CallBuiltin(host::GPRINT_TEXT, 2), line);
                            }
                        } else {
                            self.expr(a)?;
                            // A type parameter's value is what the call bound the
                            // parameter to; no static type here says more.
                            if self.cur_tparams.contains(&self.type_name(a)) {
                                self.emit_iface_box(a, line);
                                continue;
                            }
                            // `*p` hands `fmt` the struct value, not the pointer:
                            // `{30}`, never `&{30}`.
                            if matches!(
                                a,
                                Expr::Unary {
                                    op: UnOp::Deref,
                                    ..
                                }
                            ) {
                                self.b.emit(Op::CallBuiltin(host::GSTRUCT_COPY, 1), line);
                            }
                        }
                        // `fmt` renders a float at its own width's precision, so
                        // a statically-`float32` operand carries that width in.
                        // This is the only place the tag is applied — it never
                        // reaches arithmetic, where it would be a heap value.
                        if let Some(spec) = self.f32_box_spec(a) {
                            let c = self.b.add_constant(Value::str(spec));
                            self.b.emit(Op::LoadConst(c), line);
                            self.b.emit(Op::CallBuiltin(host::GF32_BOX, 2), line);
                        }
                        // Likewise for width's other half: an unsigned 64-bit
                        // operand holds the right bits but reads negative, so it
                        // carries its signedness in the same way.
                        if let Some((spec, ty)) = self.u64_box_spec(a) {
                            let c = self.b.add_constant(Value::str(spec));
                            self.b.emit(Op::LoadConst(c), line);
                            let t = self.b.add_constant(Value::str(ty));
                            self.b.emit(Op::LoadConst(t), line);
                            self.b.emit(Op::CallBuiltin(host::GU64_BOX, 3), line);
                        }
                        // `%s`/`%q`/`%x` read a `[]byte` as text and distribute
                        // over the elements of every other slice, and the values
                        // alone cannot tell the two apart — so a container
                        // operand carries its written type in.
                        if let Some(ty) = self.elem_tag_spec(a) {
                            let t = self.b.add_constant(Value::str(ty));
                            self.b.emit(Op::LoadConst(t), line);
                            self.b.emit(Op::CallBuiltin(host::GELEM_TAG, 2), line);
                        }
                        // A defined type is its base at run time, so its name
                        // exists only in the static type — and `%T` prints it.
                        // A sized integer is the same problem one level down:
                        // `int8` and `uint16` are also a bare `Value::Int`, so
                        // when no defined type claims the operand its *width*
                        // carries the name instead.
                        if let Some(ty) = self
                            .named_box_spec(a)
                            .or_else(|| self.sized_int_box_spec(a))
                            .or_else(|| self.func_box_spec(a))
                        {
                            let t = self.b.add_constant(Value::str(ty));
                            self.b.emit(Op::LoadConst(t), line);
                            self.b.emit(Op::CallBuiltin(host::GNAMED_BOX, 2), line);
                        } else {
                            // A nil pointer or channel has no type of its own at
                            // run time: it carries its static type into `fmt`.
                            let ty = match a {
                                Expr::Ident(n) => self.ptr_types.get(n).cloned(),
                                _ => None,
                            }
                            .unwrap_or_else(|| self.type_name(a));
                            if ty.starts_with('*') || ty.starts_with("chan ") {
                                let t = self.b.add_constant(Value::str(ty));
                                self.b.emit(Op::LoadConst(t), line);
                                self.b.emit(Op::CallBuiltin(host::GNIL_BOX, 2), line);
                            }
                        }
                    }
                    let argc = Self::call_arity(args.len(), &format!("fmt.{field}"), line)?;
                    self.b.emit(Op::CallBuiltin(id, argc), line);
                    return Ok(());
                }
                // Standard-library package calls.
                if pkg == "sort" {
                    // `sort.Sort` / `Stable` / `Slice` and the rest that call a
                    // `Less` method or a `less` closure never reach here: they
                    // are Go source the linker qualified (`pkg::SORT_SOURCE`).
                    // The searches and the sorted-predicates are synthesized
                    // too: `Search` takes a closure, and the rest are written
                    // beside it so the halves of one algorithm cannot drift
                    // apart. See `pkg::add_sort_search`.
                    let synth = match field.as_str() {
                        "Search" => Some("$sortSearch"),
                        "SearchInts" => Some("$searchInts"),
                        "SearchStrings" => Some("$searchStrings"),
                        "SearchFloat64s" => Some("$searchFloat64s"),
                        "IntsAreSorted" => Some("$intsAreSorted"),
                        "StringsAreSorted" => Some("$stringsAreSorted"),
                        "Float64sAreSorted" => Some("$float64sAreSorted"),
                        _ => None,
                    };
                    if let Some(target) = synth {
                        return self.call(&Expr::Ident(target.to_string()), args, false, line);
                    }
                }
                // `strings.Map` and the `*Func` family take a closure too, and
                // ride the same route to their synthesized Go bodies.
                if pkg == "strings" && crate::pkg::STRINGS_FUNC.contains(&field.as_str()) {
                    let target = format!("$strings{field}");
                    return self.call(&Expr::Ident(target), args, false, line);
                }
                if matches!(pkg.as_str(), "strings" | "strconv" | "math" | "sort" | "os") {
                    let id = host::stdlib::resolve(pkg, field).ok_or_else(|| {
                        format!("go-rs: unsupported call `{pkg}.{field}` (line {line})")
                    })?;
                    for a in args {
                        self.expr(a)?;
                    }
                    let argc = Self::call_arity(args.len(), &format!("{pkg}.{field}"), line)?;
                    self.b.emit(Op::CallBuiltin(id, argc), line);
                    // A stdlib call that panics (`strconv.FormatInt` with a bad
                    // base) unwinds to a `recover` like any other.
                    self.emit_panic_check(line);
                    return Ok(());
                }
            }
            // A method expression called in place: `T.m(x, args…)` and
            // `(*T).m(p, args…)` are `x.m(args…)` / `p.m(args…)`.
            if let Some(ty) = self.method_expr_type(recv) {
                if let Some((first, rest)) = args.split_first() {
                    // The receiver argument takes the receiver's type, which
                    // an untyped constant (`Celsius.F(100)`) only has once
                    // converted to it.
                    let first = match self.defined_types.contains_key(&ty) {
                        true => Expr::Call {
                            func: Box::new(Expr::Ident(ty)),
                            args: vec![first.clone()],
                            spread: false,
                            line,
                        },
                        false => first.clone(),
                    };
                    return self.method_call(&first, field, rest, spread, line);
                }
            }
            // Otherwise a method call `recv.method(args)`.
            return self.method_call(recv, field, args, spread, line);
        }

        // Bare-name call: a language builtin or a user function.
        if let Expr::Ident(name) = func {
            // `(*T)(x)` converts a pointer without touching it; only its
            // static type changes ([`ptr_conversion`]).
            if let Some((ty, x)) = ptr_conversion(func, args) {
                self.expr(x)?;
                // `(*[N]T)(s)` points at the first `N` elements of the slice's
                // own backing array.
                if let Some(n) = self.slice_to_array_ptr(ty, x) {
                    self.b.emit(Op::LoadInt(n as i64), line);
                    self.b.emit(Op::CallBuiltin(host::GSLICE_TO_ARRAY, 2), line);
                    self.emit_panic_check(line);
                }
                return Ok(());
            }
            // `(func(int) int)(f)` / `(chan int)(c)` / `(interface{ M() })(v)`:
            // a conversion to a written func, channel or interface type only
            // changes the static type.
            if args.len() == 1 && is_written_ref_type(name) {
                self.expr(&args[0])?;
                if name.starts_with("interface{") {
                    self.emit_iface_box(&args[0], line);
                }
                return Ok(());
            }
            // `[]T(nil)` / `map[K]V(nil)` — the typed nil of that slice or map
            // type, which is also how the parser spells a slice or map
            // element's zero value. Any other operand of a conversion to a
            // written slice or map type already has its representation.
            if args.len() == 1 && (name.starts_with("[]") || name.starts_with("map[")) {
                if matches!(&args[0], Expr::Ident(n) if n == "nil") {
                    let c = self.b.add_constant(Value::str(name.clone()));
                    self.b.emit(Op::LoadConst(c), line);
                    self.b.emit(Op::CallBuiltin(host::GNIL_OF, 1), line);
                    return Ok(());
                }
                if !is_conversion_type(name) {
                    return self.expr(&args[0]);
                }
            }
            // `[N]T(s)` — a slice converted to an array: a fresh array of the
            // slice's first `N` elements.
            if args.len() == 1 {
                if let (Some(elem), Some(n)) = (array_elem_ty(name), array_len_of(name)) {
                    let elem = elem.to_string();
                    self.expr(&args[0])?;
                    self.b.emit(Op::LoadInt(n as i64), line);
                    let c = self.b.add_constant(Value::str(elem));
                    self.b.emit(Op::LoadConst(c), line);
                    self.b.emit(Op::CallBuiltin(host::GSLICE_TO_ARRAY, 3), line);
                    self.emit_panic_check(line);
                    self.emit_array_tag(name, line);
                    return Ok(());
                }
            }
            // A type conversion `T(x)` — a builtin numeric/string/bool type name
            // applied to a single value.
            if args.len() == 1 && is_conversion_type(name) {
                // `float64(big)` with `big` an untyped constant above `int64`:
                // the exact value rounded once, not the operand wrapped in
                // `i64` first.
                if matches!(name.as_str(), "float32" | "float64") {
                    if let Some(v) = self
                        .untyped_int_const(&args[0])
                        .filter(|v| i64::try_from(*v).is_err())
                    {
                        self.b.emit(Op::LoadFloat(v as f64), line);
                        if name == "float32" {
                            self.emit_f32_round(true);
                        }
                        return Ok(());
                    }
                }
                if let (Some((lo, hi)), Some(v)) =
                    (int_type_range(name), self.untyped_int_const(&args[0]))
                {
                    if v < lo || v > hi {
                        return Err(format!(
                            "go-rs: constant {v} overflows {name} (line {line})"
                        ));
                    }
                    // The exact value, not the operand evaluated in `i64`: a
                    // constant above `int64` (`uint64(big >> 4)`) would wrap
                    // on the way. An unsigned 64-bit value is its bit pattern.
                    self.b.emit(Op::LoadInt(v as u64 as i64), line);
                } else {
                    self.expr(&args[0])?;
                }
                // `float64(u)` on an unsigned 64-bit operand widens the
                // *unsigned* value: `float64(uint64(1)<<63)` is 9.22e+18, where
                // reading the same bits as an `i64` would give -9.22e+18.
                if matches!(name.as_str(), "float32" | "float64") && self.is_u64(&args[0]) {
                    self.b.emit(Op::LoadInt(0), line);
                    self.b.emit(Op::LoadInt(host::u64_op::TOFLOAT), line);
                    self.b.emit(Op::CallBuiltin(host::GU64_ARITH, 3), line);
                    if name == "float32" {
                        self.emit_f32_round(true);
                    }
                    return Ok(());
                }
                let c = self.b.add_constant(Value::str(name.clone()));
                self.b.emit(Op::LoadConst(c), line);
                self.b.emit(Op::CallBuiltin(host::GCONV, 2), line);
                return Ok(());
            }
            // A conversion to a defined type — `Weekday(3)`, `mySlice{…}` (which
            // the parser writes as `mySlice([]int{…})`). The defined type shares
            // its base's representation, so the value is the base's conversion:
            // a predeclared base narrows or reformats through `GCONV`, and any
            // other base — a slice, map, func, chan or pointer — is the
            // identity. Only the *name* is new, and it is carried at a `fmt`
            // argument position by [`Self::named_box_spec`].
            if args.len() == 1 {
                if let Some(base) = self.defined_types.get(name).cloned() {
                    self.expr(&args[0])?;
                    if is_conversion_type(&base) {
                        let c = self.b.add_constant(Value::str(base));
                        self.b.emit(Op::LoadConst(c), line);
                        self.b.emit(Op::CallBuiltin(host::GCONV, 2), line);
                    }
                    return Ok(());
                }
            }
            // `panic(v)` records the panic then unwinds to the function's defer
            // drain (jump patched to the panic epilogue).
            if name == "panic" {
                for a in args {
                    self.emit_value(a)?;
                    // The operand is an `any`: a defined type keeps its name
                    // (and its `Error` / `String` method) through the panic.
                    self.emit_iface_box(a, line);
                }
                let argc = Self::call_arity(args.len(), "panic", line)?;
                self.b.emit(Op::CallBuiltin(host::GPANIC, argc), line);
                let j = self.b.emit(Op::Jump(0), line);
                self.panic_jumps.push(j);
                return Ok(());
            }
            // `recover()` returns the in-flight panic value (or nil) and stops it.
            if name == "recover" {
                self.b.emit(Op::CallBuiltin(host::GRECOVER, 0), line);
                return Ok(());
            }
            // `close(ch)` lowers to the channel-close op, not a builtin.
            if name == "close" {
                for a in args {
                    self.expr(a)?;
                }
                self.b
                    .emit(Op::CallBuiltin(host::GCHAN_CLOSE_CHECK, 1), line);
                self.emit_panic_check(line);
                self.b.emit(Op::ChanClose, line);

                // `close` is a statement; leave a value so ExprStmt's Pop is
                // balanced (the op consumes the channel and pushes nothing, so
                // synthesize an Undef result).
                self.b.emit(Op::LoadUndef, line);
                return Ok(());
            }
            // `append(base, xs...)` — spread every element of the slice `xs`
            // into the result (not append the slice as a single element).
            if name == "append" && spread {
                // The element type when it is a Go *value* type (a struct or a
                // fixed-size array), which `append` copies — empty otherwise.
                // Read from the static type here because the runtime cannot tell
                // a `[]T` element from a `[]*T` one, nor a `[][2]int` element
                // from a `[][]int` one.
                let elem = args
                    .last()
                    .map(|a| self.elem_type_of(&self.type_name(a)))
                    .unwrap_or_default();
                let copy_ty = if self.structs.contains(&elem) || array_elem_ty(&elem).is_some() {
                    elem
                } else {
                    String::new()
                };
                let c = self.b.add_constant(Value::str(copy_ty));
                self.b.emit(Op::LoadConst(c), line);
                for a in args {
                    self.expr(a)?;
                }
                let argc = Self::call_arity(args.len() + 1, "append", line)?;
                self.emit_append_size(args.first(), true, line);
                self.b
                    .emit(Op::CallBuiltin(host::GAPPEND_SPREAD, argc), line);
                return Ok(());
            }
            // `errors.As(err, &target)` — Go recovers the target's type from the
            // pointer at run time with reflectlite. go-rs already knows it
            // statically, so the call lowers to the vendored package's `asTag`
            // walk keyed on that type's runtime tag, and assigns the target only
            // when the walk finds a match (as Go's `As` does).
            if name == "errors.As" {
                return self.errors_as(args, line);
            }
            // `clear(x)` — empties a map, or zeroes every element of a slice.
            // The element's zero value is the static type's, so it is built
            // here and handed to the host with the element type that decides
            // how each element gets its own copy of it.
            if name == "clear" && args.len() == 1 {
                // `clear(s[i:j])` has the element type of what it slices.
                let container = match &args[0] {
                    Expr::Slice { recv, .. } => self.type_name(recv),
                    a => self.type_name(a),
                };
                // The element type as written: `[]*T` must zero to a nil
                // pointer, not a `T`, so the `*` that `elem_type_of` strips
                // is kept.
                let container = self.underlying(&container);
                let elem = array_elem_ty(&container)
                    .or_else(|| container.strip_prefix("[]"))
                    .or_else(|| map_value_ty(&container))
                    .unwrap_or("")
                    .to_string();
                self.expr(&args[0])?;
                if self.structs.contains(&self.underlying(&elem)) {
                    self.struct_lit(&self.underlying(&elem), &[])?;
                } else {
                    self.emit_zero(&elem, line);
                }
                let c = self.b.add_constant(Value::str(elem));
                self.b.emit(Op::LoadConst(c), line);
                self.b.emit(Op::CallBuiltin(host::GCLEAR, 3), line);
                return Ok(());
            }
            // The vendored `errors` package's one host intrinsic: the runtime type
            // tag a type switch dispatches on, which `asTag` compares against.
            // The `os`, `syscall`, `sync` and `fmt` host intrinsics: the file syscalls
            // behind `*os.File`, `os.Remove` and `syscall.Errno`, and the two
            // `reflect` calls `fmt`'s scanner makes, which no Go source here
            // can express.
            if let Some(&(_, id, argc)) = host::FILE_INTRINSICS
                .iter()
                .find(|(n, _, argc)| *n == name && args.len() == *argc as usize)
            {
                for a in args {
                    self.expr(a)?;
                }
                self.b.emit(Op::CallBuiltin(id, argc), line);
                return Ok(());
            }
            // The vendored `slices` package's one host intrinsic, standing in for
            // the `unsafe` address comparison in `overlaps`.
            if name == "slices.sliceOverlap" && args.len() == 2 {
                self.expr(&args[0])?;
                self.expr(&args[1])?;
                self.b.emit(Op::CallBuiltin(host::GSLICE_OVERLAP, 2), line);
                return Ok(());
            }
            // The vendored `time` package's intrinsics: the clocks, a bounded
            // real sleep, and a scheduler yield point (a `len` on a nil
            // channel, which the scheduler answers by requeueing the caller).
            if let Some(op) = match name.as_str() {
                "time.nowNano" => Some(host::GTIME_NOW),
                "time.monoNano" => Some(host::GTIME_MONO),
                "time.sleepHint" => Some(host::GTIME_SLEEP),
                _ => None,
            } {
                for a in args {
                    self.expr(a)?;
                }
                self.b.emit(Op::CallBuiltin(op, args.len() as u8), line);
                return Ok(());
            }
            if name == "time.yield" {
                self.b.emit(Op::LoadInt(-1), line);
                self.b.emit(Op::ChanLen, line);
                return Ok(());
            }
            // `$stringify`'s display copy of a struct (`pkg::add_stringify`).
            if name == "$withFields" {
                for a in args {
                    self.expr(a)?;
                }
                self.b
                    .emit(Op::CallBuiltin(host::GSTRUCT_WITH, args.len() as u8), line);
                return Ok(());
            }
            if name == "$shown" {
                for a in args {
                    self.expr(a)?;
                }
                self.b.emit(Op::CallBuiltin(host::GSHOWN, 2), line);
                return Ok(());
            }
            // The vendored `fmt` scanner's one intrinsic, standing in for
            // `reflect.Value.Type().String()`: `%T`'s text for an operand it
            // cannot scan.
            if name == "fmt.typeString" && args.len() == 1 {
                let text = Expr::Call {
                    func: Box::new(Expr::Selector {
                        recv: Box::new(Expr::Ident("fmt".to_string())),
                        field: "Sprintf".to_string(),
                    }),
                    args: vec![Expr::Str("%T".to_string()), args[0].clone()],
                    spread: false,
                    line,
                };
                return self.expr(&text);
            }
            if name == "errors.runtimeTypeTag" && args.len() == 1 {
                self.expr(&args[0])?;
                self.b.emit(Op::CallBuiltin(host::GTYPETAG, 1), line);
                return Ok(());
            }
            // Builtins that take a variable arg count.
            let simple_builtin = match name.as_str() {
                "__rust_compile" => Some(host::GFFI_COMPILE),
                "println" => Some(host::GEPRINTLN),
                "print" => Some(host::GEPRINT),
                "len" => Some(host::GLEN),
                "cap" => Some(host::GCAP),
                "append" => Some(host::GAPPEND),
                "delete" => Some(host::GDELETE),
                "copy" => Some(host::GCOPY),
                // Go 1.21 ordered builtins.
                "min" => Some(host::GMIN),
                "max" => Some(host::GMAX),
                _ => None,
            };
            // `len(ch)` / `cap(ch)`: the scheduler owns a channel's buffer, so
            // they are its ops rather than the host's container answers.
            if matches!(name.as_str(), "len" | "cap") && args.len() == 1 {
                let ty = self.type_name(&args[0]);
                if self.underlying(&ty).starts_with("chan ") {
                    self.expr(&args[0])?;
                    self.b.emit(Op::CallBuiltin(host::GCHAN_HANDLE, 1), line);
                    let op = if name == "len" {
                        Op::ChanLen
                    } else {
                        Op::ChanCap
                    };
                    self.b.emit(op, line);
                    return Ok(());
                }
            }
            if let Some(id) = simple_builtin {
                for (i, a) in args.iter().enumerate() {
                    // `append(s, v)` stores a *copy* of a struct element — the
                    // appended variable stays independent of the slice. The base
                    // slice (argument 0) is a reference and passes through; every
                    // other builtin here takes no struct by value, so the copy is
                    // asked for only where Go performs one.
                    if id == host::GAPPEND && i > 0 {
                        // The appended element takes the slice's element type,
                        // so `append(s, 1)` on a `[]float64` appends a float.
                        let elem = self.elem_type_of(&self.type_name(&args[0]));
                        self.emit_typed(a, &elem)?;
                    } else if id == host::GDELETE && i == 1 {
                        // `delete(m, 1)` on a `map[float64]V` looks the key up
                        // the same way `m[1]` does, so it converts the same way.
                        self.emit_map_key(&args[0], a)?;
                    } else {
                        self.expr(a)?;
                    }
                }
                let argc = Self::call_arity(args.len(), name, line)?;
                if id == host::GAPPEND {
                    self.emit_append_size(args.first(), false, line);
                }
                self.b.emit(Op::CallBuiltin(id, argc), line);
                return Ok(());
            }
            // A variable statically known to hold a closure — dispatch directly.
            if let Some(&id) = self.closure_vars.get(name) {
                self.emit_get(name, line);
                self.emit_closure_call(id, args, spread, line)?;
                return Ok(());
            }
            // A function value held in a variable — a func-typed parameter, a
            // captured func value inside a lambda, or a local bound to a closure
            // whose concrete target isn't known statically. Dispatch through the
            // closure's stored subroutine name-index via `Op::CallDynamic`.
            let is_value_call = self.active_captures.contains_key(name)
                || self.scope.as_ref().is_some_and(|s| s.has(name))
                || self
                    .decl_types
                    .get(name)
                    .is_some_and(|t| t.starts_with("func"))
                // A declared variable (e.g. a global in `main` bound to a func
                // value via `:=` or a multi-return destructure) that isn't a
                // top-level function — dispatch its value dynamically.
                || (self.types.contains_key(name) && !self.funcs.contains_key(name));
            if is_value_call {
                let n = self.temp_counter;
                self.temp_counter += 1;
                let cv = format!("$dc{n}");
                let ni = format!("$dni{n}");
                // Stash the closure value, then read its name-index.
                self.emit_get(name, line);
                self.emit_set(&cv, line);
                self.emit_get(&cv, line);
                self.b
                    .emit(Op::CallBuiltin(host::GCLOSURE_NAMEIDX, 1), line);
                self.emit_set(&ni, line);
                // Push self (the closure), the args, then the name-index.
                self.emit_get(&cv, line);
                let callee_ty = self.type_name(&Expr::Ident(name.clone()));
                let argc = self.emit_value_call_operands(&callee_ty, args, spread, line)?;
                self.emit_get(&ni, line);
                self.b.emit(
                    Op::CallDynamic(Self::call_arity(argc + 1, name, line)?),
                    line,
                );
                self.emit_panic_check(line);
                return Ok(());
            }
            if let Some(sig) = self.funcs.get(name) {
                let explicit = self.explicit_targs.take();
                let variadic = sig.variadic;
                let arity = sig.arity;
                let param_tys = sig.param_tys.clone();
                if variadic {
                    // Fixed params come first; the trailing arguments are packed
                    // into the variadic slice parameter (or, for `f(xs...)`, the
                    // already-a-slice argument is passed directly).
                    let what = format!("`{name}`");
                    self.emit_call_operands(&param_tys, true, args, spread, &what, line)?;
                    self.emit_targs(name, args, explicit.as_deref(), line);
                    let idx = self.b.add_name(name);
                    self.b.emit(Op::Call(idx, arity as u8), line);
                    self.emit_panic_check(line);
                    return Ok(());
                }
                if arity != args.len() {
                    return Err(format!(
                        "go-rs: `{name}` takes {arity} argument(s), got {} (line {line})",
                        args.len()
                    ));
                }
                for (i, a) in args.iter().enumerate() {
                    self.emit_arg(a, param_tys.get(i))?;
                }
                self.emit_targs(name, args, explicit.as_deref(), line);
                let idx = self.b.add_name(name);
                self.b.emit(Op::Call(idx, args.len() as u8), line);
                self.emit_panic_check(line);
                return Ok(());
            }
            // A conversion to an interface type — `error(e)`, `any(3)` — is the
            // identity: the dynamic value is unchanged, only its static type is.
            if args.len() == 1 && self.iface_names.contains(name) {
                self.expr(&args[0])?;
                self.emit_iface_box(&args[0], line);
                return Ok(());
            }
            // With an inline `rust {}` block present, an otherwise-unresolved
            // bare name may be an FFI export — dispatch it by name at runtime.
            if self.has_ffi {
                for a in args {
                    self.expr(a)?;
                }
                let c = self.b.add_constant(Value::str(name.clone()));
                self.b.emit(Op::LoadConst(c), line);
                let argc = Self::call_arity(args.len() + 1, name, line)?;
                self.b.emit(Op::CallBuiltin(host::GFFI_CALL, argc), line);
                return Ok(());
            }
            return Err(format!("go-rs: undefined: {name} (line {line})"));
        }

        // Any other callee expression yields a function value at runtime — e.g.
        // an element of a slice/map of funcs (`fns[i](x)`), a field holding a
        // closure, or the result of another call. Evaluate it and dispatch
        // dynamically through the closure's stored subroutine name-index.
        self.call_value(func, args, spread, line)
    }

    /// Call a function *value* produced by an arbitrary expression: stash it,
    /// read its subroutine name-index, then push `self`, the args, and the
    /// name-index and issue `Op::CallDynamic`.
    fn call_value(
        &mut self,
        func: &Expr,
        args: &[Expr],
        spread: bool,
        line: u32,
    ) -> Result<(), String> {
        let n = self.temp_counter;
        self.temp_counter += 1;
        let cv = format!("$cv{n}");
        let ni = format!("$cni{n}");
        self.expr(func)?;
        self.emit_set(&cv, line);
        self.emit_get(&cv, line);
        self.b
            .emit(Op::CallBuiltin(host::GCLOSURE_NAMEIDX, 1), line);
        self.emit_set(&ni, line);
        self.emit_get(&cv, line); // self (the closure)
        let callee_ty = self.type_name(func);
        let argc = self.emit_value_call_operands(&callee_ty, args, spread, line)?;
        self.emit_get(&ni, line);
        self.b.emit(
            Op::CallDynamic(Self::call_arity(argc + 1, "function value", line)?),
            line,
        );
        self.emit_panic_check(line);
        Ok(())
    }

    /// Push the operands of a call through a function *value*. When the
    /// callee's static type spells a signature they are packed as a declared
    /// function's are — the trailing arguments of a variadic one into its
    /// slice, each fixed one converted to its parameter type — and otherwise
    /// each argument takes one slot. Returns the operand count.
    fn emit_value_call_operands(
        &mut self,
        callee_ty: &str,
        args: &[Expr],
        spread: bool,
        line: u32,
    ) -> Result<usize, String> {
        match func_sig(&self.underlying(callee_ty)) {
            Some(sig) if sig.variadic || sig.params.len() == args.len() => self.emit_call_operands(
                &sig.params,
                sig.variadic,
                args,
                spread,
                "function value",
                line,
            ),
            _ => {
                for a in args {
                    self.emit_value(a)?;
                }
                Ok(args.len())
            }
        }
    }

    // ── static type inference ──────────────────────────────────────────────

    fn infer(&self, e: &Expr) -> NumType {
        match e {
            Expr::Instantiate { .. } => NumType::Unknown,
            Expr::Int(_) | Expr::Rune(_) => NumType::Int,
            Expr::Float(..) => NumType::Float,
            Expr::Str(_) => NumType::Str,
            Expr::Bool(_) => NumType::Bool,
            Expr::Ident(name) => self.types.get(name).copied().unwrap_or(NumType::Unknown),
            Expr::Unary { op, rhs } => match op {
                UnOp::Neg => self.infer(rhs),
                UnOp::Not => NumType::Bool,
                UnOp::BitNot => NumType::Int,
                // `&x` / `*p` carry the operand's category (a struct handle stays
                // a struct handle).
                UnOp::Addr | UnOp::Deref => self.infer(rhs),
            },
            Expr::Binary { op, lhs, rhs } => match op {
                BinOp::And
                | BinOp::Or
                | BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Gt
                | BinOp::Le
                | BinOp::Ge => NumType::Bool,
                // Bitwise/shift operators are integer-typed.
                BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr
                | BinOp::AndNot => NumType::Int,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    let l = self.infer(lhs);
                    let r = self.infer(rhs);
                    if *op == BinOp::Add && (l == NumType::Str || r == NumType::Str) {
                        NumType::Str
                    } else if l == NumType::Float || r == NumType::Float {
                        NumType::Float
                    } else if l == NumType::Int && r == NumType::Int {
                        NumType::Int
                    } else {
                        NumType::Unknown
                    }
                }
            },
            Expr::Call { func, args, .. } => match func.as_ref() {
                Expr::Ident(name) | Expr::Instantiate { name, .. }
                    if self.generic_fns.contains_key(name) =>
                {
                    self.call_result_types(e)
                        .first()
                        .map_or(NumType::Unknown, |t| numtype_of_ty(t))
                }
                Expr::Ident(name) => match name.as_str() {
                    "len" | "cap" | "copy" => NumType::Int,
                    // A conversion `T(x)` is typed as T.
                    n if args.len() == 1 && is_conversion_type(n) => numtype_of_ty(n),
                    _ => self
                        .funcs
                        .get(name)
                        .map(|s| s.result)
                        .unwrap_or(NumType::Unknown),
                },
                // A method call's result type is not tracked numerically yet.
                Expr::Selector { .. } => {
                    let _ = args;
                    NumType::Unknown
                }
                _ => NumType::Unknown,
            },
            // A struct field's numeric category, when the field type is known.
            Expr::Selector { recv, field } => {
                let rt = self.type_name(recv);
                self.struct_fields
                    .get(&rt)
                    .and_then(|fs| fs.iter().find(|(n, _)| n == field))
                    .map(|(_, t)| numtype_of_ty(t))
                    .unwrap_or(NumType::Unknown)
            }
            // Composite literals, indexing, make, and channel ops have no
            // known numeric category.
            // A type assertion `x.(T)` is typed as T.
            Expr::TypeAssert { ty, .. } => numtype_of_ty(ty),
            Expr::Index { .. }
            | Expr::Slice { .. }
            | Expr::SliceLit { .. }
            | Expr::MapLit { .. }
            | Expr::StructLit { .. }
            | Expr::Make { .. }
            | Expr::MakeChan { .. }
            | Expr::Recv { .. }
            | Expr::FuncLit { .. } => NumType::Unknown,
        }
    }
}

/// The fusevm subroutine name for a function or method. A method on receiver
/// type `T` (or `*T`) is named `T.method`; a plain function keeps its own name.
fn sub_name(f: &Func) -> String {
    match &f.receiver {
        Some(r) => format!("{}.{}", base_type(&r.ty), f.name),
        None => f.name.clone(),
    }
}

/// The base type name of a type string: strips a leading pointer `*`, so a
/// value receiver `T` and pointer receiver `*T` mangle to the same method set.
fn base_type(ty: &str) -> String {
    ty.trim_start_matches('*').to_string()
}

/// Whether `e` is a floating-point constant zero written out: `0.0`,
/// `float32(0)`, `-float64(0)`.
fn is_zero_float_const(e: &Expr) -> bool {
    let float = |f: &Expr| matches!(f, Expr::Ident(n) if n == "float32" || n == "float64");
    match e {
        Expr::Float(f, _) => *f == 0.0,
        Expr::Unary { op: UnOp::Neg, rhs } => is_zero_float_const(rhs),
        Expr::Call { func, args, .. } if float(func) => {
            matches!(args.as_slice(), [a] if matches!(a, Expr::Int(0)) || is_zero_float_const(a))
        }
        _ => false,
    }
}

/// How Go names an interface type in an `interface conversion` panic: a
/// program-declared one is package-qualified (`main.St`), the predeclared
/// `error` is not, and an anonymous one is spelled out by its method set.
fn iface_display(ty: &str) -> String {
    let name = base_type(ty);
    if name == "any" || name == "interface{}" {
        "interface {}".to_string()
    } else if name == "error" || name.starts_with("interface{") {
        name
    } else {
        host::package_qualified(&name)
    }
}

/// `stmts` with every `Stmt::Block` replaced by its statements, recursively —
/// a `const ( … )` group is one block.
fn flatten_blocks<'s>(stmts: &'s [Stmt], out: &mut Vec<&'s Stmt>) {
    for s in stmts {
        match s {
            Stmt::Block(ss) => flatten_blocks(ss, out),
            s => out.push(s),
        }
    }
}

/// The exact value of an untyped integer constant expression: integer
/// literals, the untyped constants `name` resolves, and the arithmetic on
/// them, folded in `i128` as Go folds constants exactly. `None` for anything
/// else — a variable, a call, a conversion (which gives the result a type), a
/// step past `i128`, or a division by zero (reported on its own).
fn fold_untyped_int(e: &Expr, name: &dyn Fn(&str) -> Option<i128>) -> Option<i128> {
    match e {
        // A source literal is never negative (`-5` is a negation), so a
        // negative one is the bit pattern of a literal above `i64` — the
        // lexer's `18446744073709551615`, the parser's `uint64(-1)` — whose
        // type the pattern alone does not tell.
        Expr::Rune(n) => Some(i128::from(*n)),
        Expr::Int(n) => (*n >= 0).then(|| i128::from(*n)),
        // A constant above `int64` is written `uint64(<bit pattern>)` by the
        // parser's exact folding; its value is the pattern read unsigned.
        Expr::Call {
            func,
            args,
            spread: false,
            ..
        } if matches!(&**func, Expr::Ident(t) if t == "uint64")
            && matches!(args.as_slice(), [Expr::Int(n)] if *n < 0) =>
        {
            match args.as_slice() {
                [Expr::Int(n)] => Some(i128::from(*n as u64)),
                _ => None,
            }
        }
        Expr::Ident(n) => name(n),
        Expr::Unary { op: UnOp::Neg, rhs } => fold_untyped_int(rhs, name)?.checked_neg(),
        Expr::Unary {
            op: UnOp::BitNot,
            rhs,
        } => Some(!fold_untyped_int(rhs, name)?),
        Expr::Binary { op, lhs, rhs } => {
            let a = fold_untyped_int(lhs, name)?;
            let b = fold_untyped_int(rhs, name)?;
            match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                BinOp::Div => a.checked_div(b),
                BinOp::Mod => a.checked_rem(b),
                BinOp::Shl => u32::try_from(b)
                    .ok()
                    .and_then(|s| a.checked_shl(s))
                    .filter(|r| r >> b == a),
                BinOp::Shr => u32::try_from(b).ok().map(|s| a >> s.min(i128::BITS - 1)),
                BinOp::BitAnd => Some(a & b),
                BinOp::BitOr => Some(a | b),
                BinOp::BitXor => Some(a ^ b),
                BinOp::AndNot => Some(a & !b),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The range of values integer type `ty` holds, for a constant converted or
/// assigned to it. `None` for any other type.
fn int_type_range(ty: &str) -> Option<(i128, i128)> {
    let (bits, signed) = match ty {
        "int8" => (8, true),
        "int16" => (16, true),
        "int32" | "rune" => (32, true),
        "int" | "int64" => (64, true),
        "uint8" | "byte" => (8, false),
        "uint16" => (16, false),
        "uint32" => (32, false),
        "uint" | "uint64" | "uintptr" => (64, false),
        _ => return None,
    };
    Some(match signed {
        true => (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1),
        false => (0, (1i128 << bits) - 1),
    })
}

/// Fold a compile-time-constant float expression to a single `f64`, evaluated
/// with exact rational arithmetic and rounded once — matching Go's
/// arbitrary-precision constant semantics (where go-rs's runtime `f64` would
/// double-round). Returns `None` for a non-constant expression or when the exact
/// values leave the range where `f64` conversion is exact, so the caller falls
/// back to ordinary runtime evaluation.
fn fold_const_float(e: &Expr) -> Option<f64> {
    let (num, den) = fold_rational(e)?;
    rational_to_f64(num, den)
}

/// Evaluate a constant numeric expression to an exact rational `(num, den)`,
/// `den > 0`. `None` if it references a variable/call or overflows `i128`.
fn fold_rational(e: &Expr) -> Option<(i128, i128)> {
    match e {
        Expr::Int(n) | Expr::Rune(n) => Some((*n as i128, 1)),
        Expr::Float(_, Some((mant, scale))) => {
            if *scale >= 0 {
                Some((*mant, pow10(*scale as u32)?))
            } else {
                Some((mant.checked_mul(pow10((-scale) as u32)?)?, 1))
            }
        }
        Expr::Float(_, None) => None,
        Expr::Unary { op: UnOp::Neg, rhs } => {
            let (a, b) = fold_rational(rhs)?;
            Some((a.checked_neg()?, b))
        }
        Expr::Binary { op, lhs, rhs } => {
            let (an, ad) = fold_rational(lhs)?;
            let (bn, bd) = fold_rational(rhs)?;
            let (n, d) = match op {
                // a/b ± c/d = (a·d ± c·b) / (b·d)
                BinOp::Add => (
                    an.checked_mul(bd)?.checked_add(bn.checked_mul(ad)?)?,
                    ad.checked_mul(bd)?,
                ),
                BinOp::Sub => (
                    an.checked_mul(bd)?.checked_sub(bn.checked_mul(ad)?)?,
                    ad.checked_mul(bd)?,
                ),
                BinOp::Mul => (an.checked_mul(bn)?, ad.checked_mul(bd)?),
                BinOp::Div => {
                    if bn == 0 {
                        return None;
                    }
                    (an.checked_mul(bd)?, ad.checked_mul(bn)?)
                }
                _ => return None,
            };
            Some(reduce(n, d))
        }
        _ => None,
    }
}

/// `10^n` as `i128`, or `None` on overflow.
fn pow10(n: u32) -> Option<i128> {
    10i128.checked_pow(n)
}

/// Reduce a rational to lowest terms with a positive denominator.
fn reduce(mut n: i128, mut d: i128) -> (i128, i128) {
    if d < 0 {
        n = -n;
        d = -d;
    }
    let g = gcd(n.unsigned_abs(), d.unsigned_abs()) as i128;
    if g > 1 {
        (n / g, d / g)
    } else {
        (n, d)
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// Convert an exact rational to the nearest `f64`, but only when both terms are
/// exactly representable (`< 2^53`) so the single IEEE division is correctly
/// rounded — Go's round-once behavior. Otherwise `None` (fall back to runtime).
fn rational_to_f64(num: i128, den: i128) -> Option<f64> {
    const LIMIT: i128 = 1 << 53;
    if num.abs() < LIMIT && den.abs() < LIMIT {
        Some(num as f64 / den as f64)
    } else {
        None
    }
}

/// Whether `name` is an imported package go-rs dispatches by name (so a `defer
/// pkg.Fn(...)` needn't snapshot the callee).
fn is_package(name: &str) -> bool {
    matches!(name, "fmt" | "strings" | "strconv" | "math" | "sort" | "os")
}

/// The verb a literal `format` applies to each operand, in operand order, with
/// whether it carries the `#` flag; a `*` width or precision operand is
/// recorded as the verb `'*'`. An explicit argument index (`%[2]d`) is read as
/// the verb `'['`, which callers treat as unknown.
fn operand_verbs(format: &str) -> Vec<(bool, char)> {
    let chars: Vec<char> = format.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            i += 1;
            continue;
        }
        i += 1;
        let mut sharp = false;
        while i < chars.len() && matches!(chars[i], '-' | '+' | '#' | ' ' | '0') {
            sharp |= chars[i] == '#';
            i += 1;
        }
        for _ in 0..2 {
            if i < chars.len() && chars[i] == '*' {
                out.push((false, '*'));
                i += 1;
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            // Only a `.` introduces the second (precision) round.
            if !(i < chars.len() && chars[i] == '.') {
                break;
            }
            i += 1;
        }
        let Some(&verb) = chars.get(i) else { break };
        i += 1;
        if verb == '%' {
            continue;
        }
        out.push((sharp, verb));
    }
    out
}

/// Normalize a written type to the runtime tag [`host::GTYPETAG`] produces:
/// pointers/named types → the base name (a pointer to a struct keeps its `*`;
/// see [`Compiler::runtime_tag`]), `[]T` → `[]`, `map[..]` → `map`,
/// `func…` → `func`, and interface types (`any`, `interface{…}`, `error`) → `""`
/// (which matches any value).
/// The runtime tag of a pointer to a basic type — `*int64`, `*string`, `*bool`,
/// `*[]byte` — spelled as `%T` prints it (`*byte` is `*uint8`, `*rune` is
/// `*int32`), or `None` for any other type. Such a pointer is boxed with this
/// tag when it enters an interface ([`Compiler::emit_iface_box`]).
fn basic_ptr_tag(ty: &str) -> Option<String> {
    let pointee = match ty.strip_prefix('*')? {
        "byte" => "uint8",
        "rune" => "int32",
        "[]byte" => "[]uint8",
        p => p,
    };
    let basic = matches!(
        pointee,
        "int"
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
            | "string"
            | "bool"
            | "[]uint8"
    );
    basic.then(|| format!("*{pointee}"))
}

/// The pointer type and operand of a conversion `(*T)(x)`, which the parser
/// keeps as a call of the name `*T` (no function can be named that).
fn ptr_conversion<'a>(func: &'a Expr, args: &'a [Expr]) -> Option<(&'a str, &'a Expr)> {
    match (func, args) {
        (Expr::Ident(ty), [x]) if ty.starts_with('*') => Some((ty.as_str(), x)),
        _ => None,
    }
}

fn type_to_tag(ty: &str) -> String {
    match ty.trim_start_matches('*') {
        "any" | "interface{}" | "interface{ }" | "error" => String::new(),
        ty => canonical_ty(ty),
    }
}

/// Whether `ty` is a written slice, array, map, func or channel type.
fn is_composite_ty(ty: &str) -> bool {
    ["[", "map[", "func(", "chan ", "<-chan ", "chan<- "]
        .iter()
        .any(|p| ty.starts_with(p))
}

/// A written type with the predeclared aliases resolved wherever they appear —
/// `byte` is `uint8`, `rune` is `int32`, `any` is `interface{}` — so two
/// spellings of one type give one runtime tag.
fn canonical_ty(ty: &str) -> String {
    map_type_words(ty, |w| {
        let canonical = match w {
            "byte" => "uint8",
            "rune" => "int32",
            "any" => "interface{}",
            _ => return None,
        };
        Some(canonical.to_string())
    })
}

/// `ty` with each type name in it replaced by `f` of it, or kept when `f`
/// answers `None`.
fn map_type_words(ty: &str, f: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        out.push_str(&f(word).unwrap_or_else(|| word.clone()));
        word.clear();
    };
    for c in ty.chars() {
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '/' | '$') {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Whether `name` is a written func, channel or interface type, which reaches
/// the compiler as a callee only through a parenthesized conversion — no
/// function can be named so.
fn is_written_ref_type(name: &str) -> bool {
    ["func(", "chan ", "chan<- ", "<-chan ", "interface{"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Whether `name` is a builtin type usable as a conversion `T(x)`.
fn is_conversion_type(name: &str) -> bool {
    matches!(
        name,
        "int"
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
            | "byte"
            | "rune"
            | "float32"
            | "float64"
            | "string"
            | "bool"
            // Slice conversions from a string: `[]byte(s)` / `[]rune(s)`.
            | "[]byte"
            | "[]rune"
    )
}

/// Whether `name` is a predeclared builtin call (referenced by name, not a value).
fn is_builtin_call(name: &str) -> bool {
    matches!(
        name,
        "len" | "cap" | "append" | "delete" | "copy" | "make" | "min" | "max" | "println" | "print"
    )
}

/// Whether `e` is a provably-nonzero constant — so an integer `/`/`%` by it can
/// never divide by zero and may use the native (register-lowered) op instead of
/// the panic-checking builtin.
fn const_int(e: &Expr) -> Option<i64> {
    match e {
        Expr::Int(n) | Expr::Rune(n) => Some(*n),
        _ => None,
    }
}

fn assign_binop(op: AssignOp) -> BinOp {
    match op {
        AssignOp::Add => BinOp::Add,
        AssignOp::Sub => BinOp::Sub,
        AssignOp::Mul => BinOp::Mul,
        AssignOp::Div => BinOp::Div,
        AssignOp::Mod => BinOp::Mod,
        AssignOp::BitAnd => BinOp::BitAnd,
        AssignOp::BitOr => BinOp::BitOr,
        AssignOp::BitXor => BinOp::BitXor,
        AssignOp::Shl => BinOp::Shl,
        AssignOp::Shr => BinOp::Shr,
        AssignOp::AndNot => BinOp::AndNot,
        AssignOp::Set => unreachable!("plain `=` is not an arithmetic assignment"),
    }
}

/// The string-comparison op for a comparison operator, or `None` if `op` is not
/// a comparison.
fn str_compare_op(op: BinOp) -> Option<Op> {
    Some(match op {
        BinOp::Eq => Op::StrEq,
        BinOp::Ne => Op::StrNe,
        BinOp::Lt => Op::StrLt,
        BinOp::Gt => Op::StrGt,
        BinOp::Le => Op::StrLe,
        BinOp::Ge => Op::StrGe,
        _ => return None,
    })
}

/// The numeric-comparison op paired with [`str_compare_op`].
fn num_compare_op(op: BinOp) -> Op {
    match op {
        BinOp::Eq => Op::NumEq,
        BinOp::Ne => Op::NumNe,
        BinOp::Lt => Op::NumLt,
        BinOp::Gt => Op::NumGt,
        BinOp::Le => Op::NumLe,
        BinOp::Ge => Op::NumGe,
        _ => unreachable!("num_compare_op on non-comparison op"),
    }
}

/// The source line a statement reports for the `--dap` marker, or 0 for
/// statements that carry no line of their own (blocks, bare expressions).
fn stmt_line(s: &Stmt) -> u32 {
    match s {
        Stmt::Var { line, .. }
        | Stmt::Short { line, .. }
        | Stmt::Assign { line, .. }
        | Stmt::AssignMulti { line, .. }
        | Stmt::IncDec { line, .. }
        | Stmt::Return(_, line)
        | Stmt::If { line, .. }
        | Stmt::For { line, .. }
        | Stmt::ForRange { line, .. }
        | Stmt::Go { line, .. }
        | Stmt::Defer { line, .. }
        | Stmt::Send { line, .. }
        | Stmt::Select { line, .. }
        | Stmt::Switch { line, .. }
        | Stmt::TypeSwitch { line, .. }
        | Stmt::Fallthrough(line)
        | Stmt::Break(line, _)
        | Stmt::Continue(line, _)
        | Stmt::Goto(_, line) => *line,
        Stmt::ExprStmt(_) | Stmt::Block(_) | Stmt::Label(..) => 0,
    }
}

/// True if any statement in `body` (recursively) evaluates a `__rust_compile`
/// call — the desugar target of an inline `rust {}` block.
fn body_has_ffi(body: &[Stmt]) -> bool {
    body.iter().any(|s| match s {
        Stmt::Var { init, .. } => init.as_ref().is_some_and(expr_has_ffi),
        Stmt::Short { values, .. } => values.iter().any(expr_has_ffi),
        Stmt::Assign { value, .. } => expr_has_ffi(value),
        Stmt::AssignMulti { values, .. } => values.iter().any(expr_has_ffi),
        Stmt::ExprStmt(e) => expr_has_ffi(e),
        Stmt::Return(vs, _) => vs.iter().any(expr_has_ffi),
        Stmt::If { then, els, .. } => body_has_ffi(then) || body_has_ffi(els),
        Stmt::For { body, .. } | Stmt::ForRange { body, .. } | Stmt::Block(body) => {
            body_has_ffi(body)
        }
        Stmt::Go { call, .. } | Stmt::Defer { call, .. } => expr_has_ffi(call),
        Stmt::Send { chan, val, .. } => expr_has_ffi(chan) || expr_has_ffi(val),
        Stmt::Select { cases, default, .. } => {
            cases.iter().any(|c| body_has_ffi(&c.body))
                || default.as_ref().is_some_and(|d| body_has_ffi(d))
        }
        Stmt::Switch { cases, default, .. } => {
            cases.iter().any(|c| body_has_ffi(&c.body))
                || default.as_ref().is_some_and(|d| body_has_ffi(d))
        }
        Stmt::TypeSwitch {
            init,
            expr,
            cases,
            default,
            ..
        } => {
            init.as_ref()
                .is_some_and(|s| body_has_ffi(std::slice::from_ref(s)))
                || expr_has_ffi(expr)
                || cases.iter().any(|c| body_has_ffi(&c.body))
                || default.as_ref().is_some_and(|d| body_has_ffi(d))
        }
        Stmt::IncDec { .. }
        | Stmt::Break(..)
        | Stmt::Continue(..)
        | Stmt::Fallthrough(_)
        | Stmt::Goto(..)
        | Stmt::Label(..) => false,
    })
}

/// True if `e` contains a `__rust_compile(...)` call.
fn expr_has_ffi(e: &Expr) -> bool {
    match e {
        Expr::Call { func, args, .. } => {
            matches!(func.as_ref(), Expr::Ident(n) if n == "__rust_compile")
                || args.iter().any(expr_has_ffi)
        }
        Expr::Unary { rhs, .. } => expr_has_ffi(rhs),
        Expr::Binary { lhs, rhs, .. } => expr_has_ffi(lhs) || expr_has_ffi(rhs),
        _ => false,
    }
}

/// Where a `return` inside a range-over-func body leaves its values: the
/// enclosing function's results are written to `values` and `set` is raised,
/// and the code after the iterator call performs the return.
struct RangeFuncReturn {
    set: String,
    values: Vec<String>,
}

/// A range-over-func loop body rewritten as the body of its `yield` closure:
/// the loop's own `break` / `continue` (unlabeled, or naming its label) become
/// `return false` / `return true`, and a `return` becomes the store described
/// by `plan` followed by `return false`. A `break` inside a nested loop,
/// `switch` or `select` belongs to that statement, and a `continue` inside a
/// nested loop to that loop, so neither is rewritten there; a nested function
/// literal keeps its own returns. `uses_return` is raised when a `return` was
/// rewritten.
fn range_func_body(
    body: &[Stmt],
    label: &Option<String>,
    plan: &RangeFuncReturn,
    uses_return: &mut bool,
) -> Result<Vec<Stmt>, String> {
    fn ours(target: &Option<String>, label: &Option<String>) -> bool {
        target.is_none() || target == label
    }
    fn walk(
        s: &Stmt,
        label: &Option<String>,
        plan: &RangeFuncReturn,
        uses_return: &mut bool,
        in_loop: bool,
        in_breakable: bool,
    ) -> Result<Vec<Stmt>, String> {
        let block = |b: &[Stmt], uses_return: &mut bool, l: bool, br: bool| {
            let mut out = Vec::new();
            for s in b {
                out.extend(walk(s, label, plan, uses_return, l, br)?);
            }
            Ok::<Vec<Stmt>, String>(out)
        };
        Ok(vec![match s {
            Stmt::Break(line, target) => {
                let nested = if target.is_none() {
                    in_loop || in_breakable
                } else {
                    false
                };
                if !nested && ours(target, label) {
                    Stmt::Return(vec![Expr::Bool(false)], *line)
                } else if target.is_some() && !ours(target, label) {
                    return Err(format!(
                        "go-rs: a labeled `break` out of a range-over-func loop is not supported (line {line})"
                    ));
                } else {
                    s.clone()
                }
            }
            Stmt::Continue(line, target) => {
                let nested = target.is_none() && in_loop;
                if !nested && ours(target, label) {
                    Stmt::Return(vec![Expr::Bool(true)], *line)
                } else if target.is_some() && !ours(target, label) {
                    return Err(format!(
                        "go-rs: a labeled `continue` out of a range-over-func loop is not supported (line {line})"
                    ));
                } else {
                    s.clone()
                }
            }
            Stmt::Return(values, line) => {
                *uses_return = true;
                let mut out = Vec::new();
                if !values.is_empty() {
                    out.push(Stmt::AssignMulti {
                        targets: plan.values.iter().map(|v| Expr::Ident(v.clone())).collect(),
                        values: values.clone(),
                        line: *line,
                    });
                }
                out.push(Stmt::Assign {
                    target: Expr::Ident(plan.set.clone()),
                    op: AssignOp::Set,
                    value: Expr::Bool(true),
                    line: *line,
                });
                out.push(Stmt::Return(vec![Expr::Bool(false)], *line));
                return Ok(out);
            }
            Stmt::If {
                init,
                cond,
                then,
                els,
                line,
            } => Stmt::If {
                init: init.clone(),
                cond: cond.clone(),
                then: block(then, uses_return, in_loop, in_breakable)?,
                els: block(els, uses_return, in_loop, in_breakable)?,
                line: *line,
            },
            Stmt::Block(b) => Stmt::Block(block(b, uses_return, in_loop, in_breakable)?),
            Stmt::For {
                label: l,
                init,
                cond,
                post,
                body,
                line,
            } => Stmt::For {
                label: l.clone(),
                init: init.clone(),
                cond: cond.clone(),
                post: post.clone(),
                body: block(body, uses_return, true, in_breakable)?,
                line: *line,
            },
            Stmt::ForRange {
                label: l,
                key,
                val,
                define,
                iter,
                body,
                line,
            } => Stmt::ForRange {
                label: l.clone(),
                key: key.clone(),
                val: val.clone(),
                define: *define,
                iter: iter.clone(),
                body: block(body, uses_return, true, in_breakable)?,
                line: *line,
            },
            Stmt::Switch {
                label: l,
                init,
                tag,
                cases,
                default,
                line,
            } => {
                let mut cs = Vec::new();
                for c in cases {
                    cs.push(SwitchCase {
                        exprs: c.exprs.clone(),
                        body: block(&c.body, uses_return, in_loop, true)?,
                    });
                }
                let default = match default {
                    Some(d) => Some(block(d, uses_return, in_loop, true)?),
                    None => None,
                };
                Stmt::Switch {
                    label: l.clone(),
                    init: init.clone(),
                    tag: tag.clone(),
                    cases: cs,
                    default,
                    line: *line,
                }
            }
            Stmt::TypeSwitch {
                init,
                bind,
                expr,
                cases,
                default,
                line,
            } => {
                let mut cs = Vec::new();
                for c in cases {
                    cs.push(TypeSwitchCase {
                        types: c.types.clone(),
                        body: block(&c.body, uses_return, in_loop, true)?,
                    });
                }
                let default = match default {
                    Some(d) => Some(block(d, uses_return, in_loop, true)?),
                    None => None,
                };
                Stmt::TypeSwitch {
                    init: init.clone(),
                    bind: bind.clone(),
                    expr: expr.clone(),
                    cases: cs,
                    default,
                    line: *line,
                }
            }
            Stmt::Select {
                cases,
                default,
                line,
            } => {
                let mut cs = Vec::new();
                for c in cases {
                    cs.push(SelectClause {
                        comm: c.comm.clone(),
                        body: block(&c.body, uses_return, in_loop, true)?,
                    });
                }
                let default = match default {
                    Some(d) => Some(block(d, uses_return, in_loop, true)?),
                    None => None,
                };
                Stmt::Select {
                    cases: cs,
                    default,
                    line: *line,
                }
            }
            other => other.clone(),
        }])
    }
    let mut out = Vec::new();
    for s in body {
        out.extend(walk(s, label, plan, uses_return, false, false)?);
    }
    Ok(out)
}

/// Add to `out` each variable `body` assigns by name — `x = …`, `x += …`,
/// `x, y = …`, `x++` — at any depth of nested statements, once each. A
/// declaration (`x := …`) makes a new variable and is not an assignment.
fn assigned_idents(body: &[Stmt], out: &mut Vec<String>) {
    let add = |e: &Expr, out: &mut Vec<String>| {
        if let Expr::Ident(n) = e {
            if !out.contains(n) {
                out.push(n.clone());
            }
        }
    };
    for s in body {
        match s {
            Stmt::Assign { target, .. } | Stmt::IncDec { target, .. } => add(target, out),
            Stmt::AssignMulti { targets, .. } => targets.iter().for_each(|t| add(t, out)),
            Stmt::If {
                init, then, els, ..
            } => {
                if let Some(i) = init {
                    assigned_idents(std::slice::from_ref(i.as_ref()), out);
                }
                assigned_idents(then, out);
                assigned_idents(els, out);
            }
            Stmt::Block(b) => assigned_idents(b, out),
            Stmt::For {
                init, post, body, ..
            } => {
                for s in [init, post].into_iter().flatten() {
                    assigned_idents(std::slice::from_ref(s.as_ref()), out);
                }
                assigned_idents(body, out);
            }
            Stmt::ForRange { body, .. } => assigned_idents(body, out),
            Stmt::Switch { cases, default, .. } => {
                cases.iter().for_each(|c| assigned_idents(&c.body, out));
                if let Some(d) = default {
                    assigned_idents(d, out);
                }
            }
            Stmt::TypeSwitch { cases, default, .. } => {
                cases.iter().for_each(|c| assigned_idents(&c.body, out));
                if let Some(d) = default {
                    assigned_idents(d, out);
                }
            }
            Stmt::Select { cases, default, .. } => {
                cases.iter().for_each(|c| assigned_idents(&c.body, out));
                if let Some(d) = default {
                    assigned_idents(d, out);
                }
            }
            _ => {}
        }
    }
}

/// The globals (`globals`: package-level and top-level `main` variables) that
/// a function literal anywhere in the program — in `main` or in any function —
/// names freely. Structural, so a literal capturing a function's own local of
/// the same name counts too, which only costs that global a cell.
fn global_cells(prog: &Program, globals: &HashSet<String>) -> HashSet<String> {
    let mut captured = HashSet::new();
    let bodies = prog.funcs.iter().flat_map(|f| f.body.iter());
    for s in prog.main.iter().chain(bodies) {
        collect_captured(s, &mut captured);
    }
    captured.retain(|n| globals.contains(n));
    captured
}

/// Whether a rune literal appears in `e`'s constant arithmetic.
fn mentions_rune_literal(e: &Expr) -> bool {
    match e {
        Expr::Rune(_) => true,
        Expr::Unary { rhs, .. } => mentions_rune_literal(rhs),
        Expr::Binary { lhs, rhs, .. } => mentions_rune_literal(lhs) || mentions_rune_literal(rhs),
        _ => false,
    }
}

/// The default type of an untyped numeric constant expression — `int` for
/// `0` or `1 << 3`, `float64` for `0.5` or `1 + 2.0`, `rune` for `'x' + 1` —
/// which is the type `n := <expr>` gives `n`. `None` when `e` is not built
/// from numeric literals alone.
fn untyped_const_default(e: &Expr) -> Option<&'static str> {
    // Go's ordering of the untyped numeric kinds: an operation between two
    // takes the later one.
    let rank = |t: &str| match t {
        "int" => 0,
        "int32" => 1,
        _ => 2,
    };
    match e {
        Expr::Int(_) => Some("int"),
        Expr::Rune(_) => Some("int32"),
        Expr::Float(..) => Some("float64"),
        Expr::Unary {
            op: UnOp::Neg | UnOp::BitNot,
            rhs,
        } => untyped_const_default(rhs),
        // A shift's result is its left operand's kind.
        Expr::Binary {
            op: BinOp::Shl | BinOp::Shr,
            lhs,
            rhs,
        } => untyped_const_default(rhs).and(untyped_const_default(lhs)),
        Expr::Binary {
            op:
                BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::AndNot,
            lhs,
            rhs,
        } => {
            let (l, r) = (untyped_const_default(lhs)?, untyped_const_default(rhs)?);
            Some(if rank(l) >= rank(r) { l } else { r })
        }
        _ => None,
    }
}
