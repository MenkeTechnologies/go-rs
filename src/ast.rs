//! The Go abstract syntax tree go-rs parses into and lowers from.
//!
//! Models a single-file `package main` program: a package clause, imports,
//! `type T struct` declarations, and top-level `func` / method declarations.
//! `func main` is the entry point; every other `func` (and every method)
//! becomes a fusevm subroutine (see [`crate::compiler`]). The grammar covers
//! arithmetic/control flow, composite types (slices, maps, structs, interfaces,
//! indexing, `range`, composite literals), and concurrency (`go`, `chan`, `<-`,
//! `close`) lowered onto fusevm's cooperative scheduler.

/// A parsed Go source file.
#[derive(Debug, Clone)]
pub struct Program {
    /// The package name (`package main` → `"main"`).
    pub package: String,
    /// Imported package paths, in source order (e.g. `"fmt"`).
    pub imports: Vec<String>,
    /// The name each import binds in this file and the path it names: the
    /// written alias (`import str "strings"`), else the package's own name.
    pub import_names: Vec<(String, String)>,
    /// `type T struct { … }` declarations.
    pub types: Vec<StructDecl>,
    /// `type I interface { … }` declarations (method-set names).
    pub interfaces: Vec<InterfaceDecl>,
    /// The body of `func main`, run in the global scope.
    pub main: Vec<Stmt>,
    /// Every top-level `func` other than `main` (including methods), lowered to
    /// subroutines.
    pub funcs: Vec<Func>,
    /// `type Name <base>` over a non-struct, non-interface base, as name → the
    /// base type as written. A defined type shares its base's representation, so
    /// it is transparent to every operation; the name is carried only where Go
    /// makes it observable — `%T`, `%#v` and method dispatch.
    pub defined: Vec<(String, String)>,
    /// Every `const` this file declares without a type (`const big = 1 << 70`),
    /// as `(name, line)`. A constant is lowered as a `Stmt::Var`, so this is
    /// what tells the compiler that declaration is an untyped constant it may
    /// fold and range-check.
    pub untyped_consts: Vec<(String, u32)>,
    /// The types the parser had to give a name of its own ([`Instance`]).
    pub instances: Vec<Instance>,
}

/// A type whose name in the program is not the one Go shows: an instantiation
/// written with concrete arguments (`Stack[int]`), or a type declared in a
/// function body beside another of its name ([`crate::instances`]).
#[derive(Debug, Clone)]
pub struct Instance {
    pub name: String,
    /// The declared name, and the type arguments as written types — none for a
    /// local type.
    pub base: String,
    pub args: Vec<String>,
}

/// Separates an instance's name from its number. It is a letter, so the name is
/// one word to everything that reads a type spelling.
pub const INSTANCE_MARK: char = 'ǃ';

/// The name of instance number `n` of `base`.
pub fn instance_name(base: &str, n: usize) -> String {
    format!("{base}{INSTANCE_MARK}{n}")
}

/// The generic type an instance's name was made from; `ty` itself otherwise.
pub fn instance_base(ty: &str) -> &str {
    ty.split_once(INSTANCE_MARK).map_or(ty, |(base, _)| base)
}

/// What selector `x.name` denotes on a struct type, by Go's rule: the
/// shallowest depth holding any field or method named `name` decides, and it
/// must hold exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selected {
    /// No field or method of that name at any depth.
    Nothing,
    /// A field, declared or promoted.
    Field,
    /// A method, found `depth` embedded fields down (0: declared on the type).
    Method { depth: usize },
    /// Two or more at the shallowest depth — a compile error to select.
    Ambiguous,
}

impl Program {
    /// Whether `ty` is a defined type (`type Celsius float64`) whose underlying
    /// type is a scalar ([`is_scalar_basic`]). Such a value has no address of
    /// its own, so `&x` is the variable's cell, and in an interface the pointer
    /// carries the `*T` tag beside the value's `T` (Go's method sets: `T`
    /// has the value-receiver methods, `*T` all of them).
    pub fn is_scalar_defined(&self, ty: &str) -> bool {
        let mut t = ty;
        // A chain of definitions (`type A B; type B int`) is finite in valid
        // Go; the bound only guards a cyclic program against looping.
        for _ in 0..=self.defined.len() {
            match self.defined.iter().find(|(n, _)| n == t) {
                Some((_, base)) if base != t => t = base,
                Some(_) => return false,
                None => return t != ty && is_scalar_basic(t),
            }
        }
        false
    }

    /// Resolve selector `name` on struct type `ty` ([`Selected`]). Two at the
    /// shallowest depth (`struct { A; B }` where both have `String`) make it
    /// ambiguous, and a field there shadows any method deeper down. A type
    /// reached twice at one depth counts twice, and one already searched at a
    /// shallower depth is not searched again (`go/types`
    /// `lookupFieldOrMethod`).
    pub fn lookup_selector(&self, ty: &str, name: &str) -> Selected {
        let base = |t: &str| t.trim_start_matches('*').to_string();
        let mut level: Vec<(String, usize)> = vec![(base(ty), 1)];
        let mut seen: Vec<String> = Vec::new();
        for depth in 0..16 {
            let mut found = 0;
            let mut method = false;
            let mut next: Vec<(String, usize)> = Vec::new();
            for (t, mult) in &level {
                let declared = self.funcs.iter().any(|f| {
                    f.name == name && f.receiver.as_ref().is_some_and(|r| base(&r.ty) == *t)
                });
                let in_iface = self.interfaces.iter().any(|i| {
                    i.name == *t && i.methods.iter().any(|m| m.split('/').next() == Some(name))
                });
                let decl = self.types.iter().find(|s| s.name == *t);
                let field = decl.is_some_and(|s| s.fields.iter().any(|f| f.name == name));
                if declared || in_iface || field {
                    found += mult;
                    method = !field;
                }
                for f in decl.iter().flat_map(|s| &s.fields) {
                    if decl.is_some_and(|s| s.is_embedded(&f.name)) {
                        let inner = base(&f.ty);
                        match next.iter_mut().find(|(n, _)| *n == inner) {
                            Some((_, m)) => *m += mult,
                            None => next.push((inner, *mult)),
                        }
                    }
                }
            }
            match (found, method) {
                (0, _) => {}
                (1, true) => return Selected::Method { depth },
                (1, false) => return Selected::Field,
                _ => return Selected::Ambiguous,
            }
            seen.extend(level.into_iter().map(|(t, _)| t));
            next.retain(|(t, _)| !seen.contains(t));
            if next.is_empty() {
                return Selected::Nothing;
            }
            level = next;
        }
        Selected::Nothing
    }

    /// Whether `name` on struct type `ty` is a method promoted through an
    /// embedded field — not declared on `ty`, not ambiguous, not shadowed.
    pub fn promotes_method(&self, ty: &str, name: &str) -> bool {
        matches!(self.lookup_selector(ty, name), Selected::Method { depth } if depth > 0)
    }
}

/// A `type T struct { field T; … }` declaration.
#[derive(Debug, Clone)]
pub struct StructDecl {
    pub name: String,
    pub fields: Vec<Param>,
    /// The fields declared without a name (`struct { Base; *pkg.Ptr }`), whose
    /// name is their type's — the ones that promote fields and methods. A named
    /// field whose name happens to be its type's (`Kind Kind`) is not one.
    pub embedded: Vec<String>,
    /// A generic type's parameter names (`type Pair[K, V any] struct`), which
    /// its field types spell.
    pub type_params: Vec<String>,
}

impl StructDecl {
    /// Whether field `name` is an embedded field.
    pub fn is_embedded(&self, name: &str) -> bool {
        self.embedded.iter().any(|e| e == name)
    }
}

/// A `type I interface { m(...) ...; … }` declaration — its method-set names.
#[derive(Debug, Clone)]
pub struct InterfaceDecl {
    pub name: String,
    /// The method set, each entry encoded by [`method_sig`].
    pub methods: Vec<String>,
    /// The interfaces it embeds (`RuneReader` in `io.RuneScanner`), as
    /// written and then qualified by the linker, which folds their methods
    /// into [`Self::methods`] once every package is merged
    /// (`pkg::flatten_embedded_interfaces`).
    pub embeds: Vec<String>,
}

/// The canonical encoding of one method in a method set: `name/arity:results`
/// (`Unwrap/0:error`, `Unwrap/0:[]error`, `Is/1:bool`).
///
/// Interface satisfaction compares method *signatures*, not just names — the
/// `errors` package turns on telling `Unwrap() error` from `Unwrap() []error`
/// apart. Parameter *types* are not part of the encoding, only how many there
/// are: go-rs cannot tell a named parameter from an unnamed one in an interface
/// method without a full type parse, and two same-named methods that differ only
/// in parameter types do not arise in practice.
/// Whether `ty` names a predeclared scalar type — a number, string or bool.
pub fn is_scalar_basic(ty: &str) -> bool {
    matches!(
        ty,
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
            | "complex64"
            | "complex128"
            | "string"
            | "bool"
            | "byte"
            | "rune"
    )
}

pub fn method_sig(name: &str, arity: usize, results: &[String]) -> String {
    format!("{name}/{arity}:{}", results.join(","))
}

/// A top-level function or method declaration.
#[derive(Debug, Clone)]
pub struct Func {
    pub name: String,
    /// The receiver for a method (`func (r T) m()`); `None` for a plain `func`.
    pub receiver: Option<Param>,
    pub params: Vec<Param>,
    /// True if the last parameter is variadic (`args ...T`); inside the body it
    /// binds a slice of the trailing arguments.
    pub variadic: bool,
    /// Result types in declaration order.
    pub results: Vec<String>,
    /// Result names, aligned with `results` (`""` for an unnamed result). When
    /// any result is named, they become zero-initialized locals the body can read
    /// and assign, and a bare `return` yields their current values.
    pub result_names: Vec<String>,
    pub body: Vec<Stmt>,
    pub line: u32,
    /// The type parameters of a generic function (`func F[T any, U any]`), or
    /// of the generic type a method's receiver names (`func (s *S[T])`), in
    /// declaration order. Their bindings reach the body at run time through
    /// the type-argument channel (`host::GTARG`).
    pub type_params: Vec<String>,
    /// What a call of a generic function infers its type arguments from.
    pub inference: Inference,
}

/// The types of a generic function's signature with the type arguments the
/// erased [`Param::ty`] drops.
#[derive(Debug, Clone, Default)]
pub struct Inference {
    /// Each parameter's type (`*Stack[T]`).
    pub params: Vec<String>,
    /// The type parameters whose constraint has one composite core type
    /// (`M ~map[K]V`), with that type.
    pub cores: Vec<(String, String)>,
}

/// A single function parameter: a name and its declared Go type.
#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty: String,
}

/// A statement.
#[derive(Debug, Clone)]
pub enum Stmt {
    /// `var name [T] [= init]`.
    Var {
        name: String,
        ty: Option<String>,
        init: Option<Expr>,
        line: u32,
    },
    /// `name, ... := expr, ...` (short variable declaration).
    Short {
        names: Vec<String>,
        values: Vec<Expr>,
        line: u32,
    },
    /// `target op= value` (op = `=`, `+=`, `-=`, `*=`, `/=`, `%=`). The target
    /// is an lvalue: an identifier, an index (`x[i]`), or a field (`x.f`).
    Assign {
        target: Expr,
        op: AssignOp,
        value: Expr,
        line: u32,
    },
    /// `t0, t1, … = v0, v1, …` — parallel assignment to existing lvalues. All
    /// right-hand sides are evaluated before any assignment (so `a, b = b, a`
    /// swaps).
    AssignMulti {
        targets: Vec<Expr>,
        values: Vec<Expr>,
        line: u32,
    },
    /// `target++` / `target--` (target is an lvalue expression).
    IncDec { target: Expr, inc: bool, line: u32 },
    /// A bare expression evaluated for effect (e.g. a call).
    ExprStmt(Expr),
    /// `return [expr [, expr …]]` — zero, one, or multiple result values.
    Return(Vec<Expr>, u32),
    /// `if [init;] cond { then } [else els]`.
    If {
        init: Option<Box<Stmt>>,
        cond: Expr,
        then: Vec<Stmt>,
        els: Vec<Stmt>,
        line: u32,
    },
    /// `for [init;] [cond;] [post] { body }` — covers the infinite, condition-
    /// only, and three-clause forms.
    For {
        /// The `label:` written before this loop, if any. See [`Stmt::Break`].
        label: Option<String>,
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        post: Option<Box<Stmt>>,
        body: Vec<Stmt>,
        line: u32,
    },
    /// `for [key[, val]] := range iter { body }` over a slice, map, or string.
    /// `define` is true for `:=`, false for `=`; `key`/`val` are `None` for the
    /// blank identifier `_` or an omitted value.
    ForRange {
        /// The `label:` written before this loop, if any.
        label: Option<String>,
        key: Option<String>,
        val: Option<String>,
        define: bool,
        iter: Expr,
        body: Vec<Stmt>,
        line: u32,
    },
    /// `go f(args)` — spawn a goroutine running the named function.
    Go { call: Expr, line: u32 },
    /// `defer f(args)` — evaluate `f` and `args` now, call at function return in
    /// LIFO order.
    Defer { call: Expr, line: u32 },
    /// `ch <- val` — send `val` on channel `ch`.
    Send { chan: Expr, val: Expr, line: u32 },
    /// `select { case …: …; default: … }` over channel operations.
    Select {
        cases: Vec<SelectClause>,
        default: Option<Vec<Stmt>>,
        line: u32,
    },
    /// `switch [init;] [tag] { case …: …; default: … }`. With no `tag`, each
    /// case expression is a boolean condition (expression switch). Cases run the
    /// first match then break (no implicit fallthrough).
    Switch {
        /// The `label:` written before this switch, if any — a labeled `break`
        /// may leave a `switch`, though a labeled `continue` may not.
        label: Option<String>,
        init: Option<Box<Stmt>>,
        tag: Option<Expr>,
        cases: Vec<SwitchCase>,
        default: Option<Vec<Stmt>>,
        line: u32,
    },
    /// `switch [init;] [v :=] x.(type) { case T: … }` — dispatch on the runtime
    /// type of `x`. `bind` names the value (as `v`) inside each case body.
    TypeSwitch {
        init: Option<Box<Stmt>>,
        bind: Option<String>,
        expr: Expr,
        cases: Vec<TypeSwitchCase>,
        default: Option<Vec<Stmt>>,
        line: u32,
    },
    /// `fallthrough` — transfer to the next `switch` case's body.
    Fallthrough(u32),
    /// `goto label` — jump to the statement `label:` introduces in the same
    /// function.
    Goto(String, u32),
    /// The position of a `label:` — the target of a `goto`. It is emitted as
    /// its own statement, just before the statement the label introduces, so
    /// the labeled statement itself is left as it is.
    Label(String, u32),
    /// `break`.
    /// `break` / `break label` — the label names an enclosing labeled loop or
    /// `switch`, which is the one this leaves.
    Break(u32, Option<String>),
    /// `continue`.
    /// `continue` / `continue label` — the label names the enclosing labeled
    /// loop whose next iteration to step to.
    Continue(u32, Option<String>),
    /// A `{ ... }` block.
    Block(Vec<Stmt>),
}

/// One `case` clause of a `switch`: the case expressions (`case a, b:` matches
/// either) and the statements to run.
#[derive(Debug, Clone)]
pub struct SwitchCase {
    pub exprs: Vec<Expr>,
    pub body: Vec<Stmt>,
}

/// One `case` clause of a type switch: the case types (`case int, string:`) and
/// the statements to run.
#[derive(Debug, Clone)]
pub struct TypeSwitchCase {
    pub types: Vec<String>,
    pub body: Vec<Stmt>,
}

/// One `case` clause of a `select`.
#[derive(Debug, Clone)]
pub struct SelectClause {
    pub comm: SelectComm,
    pub body: Vec<Stmt>,
}

/// The communication operation of a `select` case.
#[derive(Debug, Clone)]
pub enum SelectComm {
    /// `case [v :=] <-ch:` — receive, optionally binding the value.
    Recv {
        bind: Option<String>,
        /// The `ok` of `case v, ok := <-ch:` — false when the channel is closed
        /// and drained, which is a *ready* case rather than a blocked one.
        ok_bind: Option<String>,
        chan: Expr,
        /// `:=` rather than `=`: the case declares `bind` / `ok_bind`.
        define: bool,
    },
    /// `case ch <- val:` — send.
    Send { chan: Expr, val: Expr },
}

/// Compound-assignment operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    AndNot,
}

/// An expression.
#[derive(Debug, Clone)]
pub enum Expr {
    Int(i64),
    /// A rune literal: an untyped constant like [`Expr::Int`] whose default
    /// type is `rune` (`int32`) rather than `int`.
    Rune(i64),
    /// A float literal: its `f64` value plus, when representable, an exact
    /// decimal `(mantissa, scale)` (`mantissa · 10⁻ˢᶜᵃˡᵉ`) for constant folding.
    Float(f64, Option<(i128, i32)>),
    Str(String),
    Bool(bool),
    Ident(String),
    /// A unary operation (`-x`, `!x`).
    Unary {
        op: UnOp,
        rhs: Box<Expr>,
    },
    /// A binary operation.
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// A call `func(args)`. `spread` is true for `f(xs...)` — the last argument
    /// is a slice expanded into the callee's variadic parameter.
    Call {
        func: Box<Expr>,
        args: Vec<Expr>,
        spread: bool,
        line: u32,
    },
    /// A selector `recv.field` (e.g. `fmt.Println`, or a struct field read).
    Selector {
        recv: Box<Expr>,
        field: String,
    },
    /// An index `recv[index]` — slice element or map lookup.
    Index {
        recv: Box<Expr>,
        index: Box<Expr>,
    },
    /// A slice expression `recv[low:high]` (either bound optional: `s[lo:]`,
    /// `s[:hi]`, `s[:]`), or the three-index full slice `recv[low:high:max]`
    /// whose `max` caps the result's capacity at `max - low`.
    Slice {
        recv: Box<Expr>,
        low: Option<Box<Expr>>,
        high: Option<Box<Expr>>,
        max: Option<Box<Expr>>,
    },
    /// A slice composite literal `[]T{elems}`, or — when `array_len` is set — a
    /// fixed-size array literal `[N]T{elems}` / `[...]T{elems}`.
    ///
    /// Both build the same heap object; the length is what separates them, and
    /// it is what the *static* type says. A Go array is a **value**: it is
    /// copied at assignment, argument bind, return, container read/store,
    /// channel send, `append` and `range`. A slice is a reference. Carrying the
    /// length here is what lets the compiler name the type `[N]T` rather than
    /// `[]T` and so fire those copies (`Compiler::emit_copy_for`).
    SliceLit {
        elem_ty: String,
        elems: Vec<Expr>,
        array_len: Option<usize>,
    },
    /// A map composite literal `map[K]V{k: v, …}`.
    MapLit {
        key_ty: String,
        val_ty: String,
        pairs: Vec<(Expr, Expr)>,
    },
    /// A struct composite literal `T{…}` (positional or `field: value`).
    StructLit {
        type_name: String,
        fields: Vec<(Option<String>, Expr)>,
    },
    /// `make([]T, len)` (a slice) or `make(map[K]V)` (a map). `elem_zero` is the
    /// slice element's zero value, `elem_ty` the element type as written (which
    /// fixes the width of arithmetic on an element).
    Make {
        is_map: bool,
        elem_ty: String,
        len: Option<Box<Expr>>,
        /// `make([]T, len, cap)`'s third argument. The slice's backing array is
        /// `cap` long, so `cap(s)` reports it and appends up to it write in
        /// place instead of reallocating.
        cap: Option<Box<Expr>>,
        elem_zero: Box<Expr>,
    },
    /// `make(chan T, cap)` — a channel with buffer capacity `cap` (0 if omitted).
    /// `elem_ty` is the written `T`: a receive from a closed channel yields that
    /// type's zero value, which the compiler can only emit if it kept the type.
    MakeChan {
        cap: Option<Box<Expr>>,
        elem_ty: String,
    },
    /// `<-ch` — receive a value from channel `ch`.
    Recv {
        chan: Box<Expr>,
    },
    /// A function literal `func(params) results { body }` — a closure. Captured
    /// variables (free vars of the body) are bound by value at creation.
    FuncLit {
        params: Vec<Param>,
        results: Vec<String>,
        /// Result names aligned with `results` (`""` for an unnamed result);
        /// all empty unless the literal declares named results.
        result_names: Vec<String>,
        body: Vec<Stmt>,
        /// True if the last parameter is variadic (`a ...T`). As on a declared
        /// function, `Param::ty` then names the *element* type; the call site
        /// packs the trailing arguments into the slice the body binds.
        variadic: bool,
    },
    /// An explicitly instantiated generic function, `F[int, string]`: the
    /// function's name and the written type arguments. Only the callee of a
    /// call keeps them; elsewhere the instantiation is the plain name.
    Instantiate {
        name: String,
        targs: Vec<String>,
    },
    /// A type assertion `expr.(ty)` (`ty == "type"` marks the type-switch guard).
    TypeAssert {
        expr: Box<Expr>,
        ty: String,
    },
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    /// `^x` — bitwise complement.
    BitNot,
    /// `&x` — address-of. go-rs composite values are heap handles (reference
    /// types), so this is a no-copy reference.
    Addr,
    /// `*p` — pointer dereference; identity on a go-rs handle.
    Deref,
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    /// Bitwise `&` `|` `^` `<<` `>>` `&^` (integer operations).
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    AndNot,
}

/// Attach a `label:` to the statement it introduces, when that statement is a
/// `for` or a `switch` — the only things a labeled `break` or `continue` can
/// name. Returns whether it was one; any statement may still be the target of
/// a `goto`, which the parser marks separately.
pub fn set_stmt_label(s: &mut Stmt, name: &str) -> bool {
    match s {
        Stmt::For { label, .. } | Stmt::ForRange { label, .. } | Stmt::Switch { label, .. } => {
            *label = Some(name.to_string());
            true
        }
        _ => false,
    }
}

/// The element type of a written fixed-size array type `[N]T`, or `None` for
/// anything else — including the slice type `[]T`, whose empty bracket is the
/// one thing that distinguishes the two spellings.
///
/// `[N]T` is the *value* form and `[]T` the reference form, so this predicate is
/// what every copy site consults. `N` is already folded to a decimal literal by
/// the parser, so it never contains a bracket of its own and the first `]` is
/// the closing one. A size the parser could not fold is written `[]T`, which
/// reads here as a slice — the pre-array behaviour, not a wrong answer about a
/// different type.
pub fn array_elem_ty(ty: &str) -> Option<&str> {
    let rest = ty.strip_prefix('[')?;
    let close = rest.find(']')?;
    if close == 0 {
        return None; // `[]T` — a slice.
    }
    Some(&rest[close + 1..])
}

/// The length of a written fixed-size array type `[N]T`, or `None`.
pub fn array_len_of(ty: &str) -> Option<usize> {
    let rest = ty.strip_prefix('[')?;
    let close = rest.find(']')?;
    rest[..close].parse().ok()
}

/// A function type's signature, read back from the spelling the parser gives
/// it: `func(int, ...string) (int, error)`. Parameter names are not part of the
/// spelling, and a variadic parameter is spelled `...T` with `T` its element
/// type, which is what `params` holds for it.
#[derive(Debug, Clone, PartialEq)]
pub struct FuncSig {
    pub params: Vec<String>,
    pub variadic: bool,
    pub results: Vec<String>,
}

/// Spell a function type the way Go's `%T` does: `func(int, ...string) int`,
/// with a parenthesized result list for anything but exactly one result.
pub fn func_type_spelling(params: &[String], variadic: bool, results: &[String]) -> String {
    let n = params.len();
    let ps: Vec<String> = params
        .iter()
        .enumerate()
        .map(|(i, t)| match variadic && i + 1 == n {
            true => format!("...{t}"),
            false => t.clone(),
        })
        .collect();
    let rs = match results.len() {
        0 => String::new(),
        1 => format!(" {}", results[0]),
        _ => format!(" ({})", results.join(", ")),
    };
    format!("func({}){rs}", ps.join(", "))
}

/// Split a type list at its top-level `, ` separators — a comma nested in a
/// bracket, parenthesis or brace belongs to the type it is in.
pub fn split_type_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

/// The key of the pseudo-field a generic struct literal carries its written type
/// arguments in, as an [`Expr::Instantiate`]: `Stack[int]{…}`.
pub const TARGS_FIELD: &str = "$targs";

/// The signature of a function type spelled by [`func_type_spelling`], or
/// `None` when `ty` is not one.
pub fn func_sig(ty: &str) -> Option<FuncSig> {
    let rest = ty.trim().strip_prefix("func(")?;
    let mut depth = 1i32;
    let close = rest.char_indices().find_map(|(i, c)| {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        (depth == 0).then_some(i)
    })?;
    let mut params = split_type_list(&rest[..close]);
    let variadic = params.last().is_some_and(|p| p.starts_with("..."));
    if variadic {
        let last = params.pop().unwrap_or_default();
        params.push(last.trim_start_matches("...").to_string());
    }
    let tail = rest[close + 1..].trim();
    let results = match tail.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        Some(list) => split_type_list(list),
        None if tail.is_empty() => Vec::new(),
        None => vec![tail.to_string()],
    };
    Some(FuncSig {
        params,
        variadic,
        results,
    })
}

#[cfg(test)]
mod func_sig_tests {
    use super::*;

    fn s(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn spelling_round_trips_through_func_sig() {
        let cases: &[(&[&str], bool, &[&str], &str)] = &[
            (&[], false, &[], "func()"),
            (&["string", "int"], true, &["int"], "func(string, ...int) int"),
            (&["int"], false, &["int", "error"], "func(int) (int, error)"),
            (
                &["map[string]func(int, int) bool", "[]struct{a int; b int}"],
                false,
                &["func() (V, bool)", "func()"],
                "func(map[string]func(int, int) bool, []struct{a int; b int}) (func() (V, bool), func())",
            ),
        ];
        for (params, variadic, results, spelled) in cases {
            let text = func_type_spelling(&s(params), *variadic, &s(results));
            assert_eq!(&text, spelled);
            let sig = func_sig(&text).expect("a function type");
            assert_eq!(sig.params, s(params), "{text}");
            assert_eq!(sig.variadic, *variadic, "{text}");
            assert_eq!(sig.results, s(results), "{text}");
        }
    }

    #[test]
    fn non_function_types_have_no_signature() {
        for ty in [
            "func",
            "int",
            "[]func()",
            "map[string]func()",
            "chan func()",
            "",
        ] {
            assert_eq!(func_sig(ty), None, "{ty}");
        }
    }
}
