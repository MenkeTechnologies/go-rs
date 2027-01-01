//! A recursive-descent parser for the slice-1 Go grammar.
//!
//! Consumes the [`crate::lexer`] token stream — already carrying Go's
//! automatically-inserted semicolons — and builds a [`crate::ast::Program`].
//! The grammar covers a single-file `package main`: the package clause, imports,
//! `type T struct` declarations, and top-level `func` / method declarations whose
//! bodies use `:=`/`var`, assignment to lvalues (ident / index / field),
//! `if`/`else`, three-clause/condition/infinite `for`, `for … range`,
//! `return`/`break`/`continue`, and the usual expression forms including
//! composite literals (`[]T{…}`, `map[K]V{…}`, `T{…}`), indexing, `make`, and
//! `fmt.Println`-style selector calls.

use crate::ast::*;
use crate::lexer::{lex, Tok, Token};
use std::collections::{HashMap, HashSet};

/// The two kinds of `type` declaration the parser produces.
enum TypeDecl {
    Struct(StructDecl),
    Interface(InterfaceDecl),
}

/// Parse Go source into a [`Program`].
pub fn parse(src: &str) -> Result<Program, String> {
    let (mut tokens, alias_targets) = resolve_type_aliases(lex(src)?);
    // A package's own generic declarations stay erased: the linker renames
    // types by package, and the instances are the program's.
    let mut raw = Vec::new();
    if declares_main(&tokens) {
        let (scoped, mut local) = crate::instances::scope_local_types(tokens);
        let (written, mut concrete) = crate::instances::instantiate(scoped);
        tokens = written;
        raw.append(&mut local);
        raw.append(&mut concrete);
    }
    let mut p = Parser::new(tokens);
    p.alias_targets = alias_targets;
    // Integer constants first: a defined type's base can be an array sized by
    // one (`type d [MaxCase]rune`), or by an imported package's
    // (`[utf8.UTFMax]byte`).
    p.seed_imported_consts();
    p.scan_int_consts();
    // Pre-scan `type Name <base>` over a non-struct base, with the real type
    // grammar rather than a token pattern — the base can be any type expression
    // (`map[string][]int`, `func(int) (int, error)`). A use site can precede the
    // declaration, and `Name{…}` only parses as a composite literal if the base
    // is one, so the names have to be known before the program is walked.
    p.scan_defined_types();
    p.instances = raw
        .iter()
        .filter_map(|r| r.spelled(|arg| p.type_text(arg)))
        .collect();
    p.program()
}

/// Whether the file is `package main`.
fn declares_main(tokens: &[Token]) -> bool {
    let first = tokens.iter().position(|t| t.kind == Tok::Package);
    first.is_some_and(
        |i| matches!(tokens.get(i + 1).map(|t| &t.kind), Some(Tok::Ident(n)) if n == "main"),
    )
}

impl Parser {
    /// A parser over `tokens` with the declaration-level pre-scans that need
    /// only the token stream done: struct, interface and generic names.
    fn new(tokens: Vec<Token>) -> Parser {
        // Pre-scan `type <IDENT> struct` so a `T{…}` composite literal can be
        // told apart from an identifier `T` followed by a block `{`.
        let struct_names = scan_type_names(&tokens, &Tok::Struct);
        let iface_names = scan_type_names(&tokens, &Tok::Interface);
        let scalar_defined = scan_scalar_defined(&tokens);
        // Pre-scan generic declarations — a `func Name[…]` / `type Name[…]`
        // (Go 1.18 type parameters). go-rs is dynamically typed on the fusevm
        // value model, so generics are handled by *erasure*: the
        // type-parameter and type-argument brackets are consumed and dropped.
        // Recording the generic names lets a use site (`Name[int](…)`) tell an
        // instantiation apart from an index `xs[i]`.
        let generic_names = scan_generic_names(&tokens);
        Parser {
            tokens,
            pos: 0,
            struct_names,
            iface_names,
            scalar_defined,
            generic_names,
            no_composite: false,
            anon_structs: HashMap::new(),
            anon_interfaces: HashMap::new(),
            local_types: Vec::new(),
            local_interfaces: Vec::new(),
            defined: HashMap::new(),
            int_consts: HashMap::new(),
            untyped_consts: Vec::new(),
            type_param_cores: HashMap::new(),
            type_params: Vec::new(),
            pkg_names: HashSet::new(),
            imported: Vec::new(),
            check_returns: false,
            alias_targets: Vec::new(),
            instances: Vec::new(),
            keep_targs: false,
        }
    }

    /// The written type `tokens` spell, read by the type grammar.
    fn type_text(&self, tokens: &[Token]) -> Option<String> {
        let mut tokens = tokens.to_vec();
        tokens.push(Token {
            kind: Tok::Eof,
            line: 0,
        });
        let mut p = Parser::new(tokens);
        p.int_consts.clone_from(&self.int_consts);
        p.type_name().ok()
    }
}

struct Parser {
    /// The tokens of every type alias's target ([`resolve_type_aliases`]) —
    /// removed from [`Self::tokens`] with their declarations, but an import
    /// they name is used.
    alias_targets: Vec<Token>,
    /// [`Program::instances`].
    instances: Vec<Instance>,
    /// Whether a type is read with its type arguments rather than erased.
    keep_targs: bool,
    tokens: Vec<Token>,
    pos: usize,
    /// Names declared as `type T struct` — enables `T{…}` composite literals.
    struct_names: HashSet<String>,
    /// Names declared as `type I interface` — their zero value is `nil`.
    iface_names: HashSet<String>,
    /// Defined types over a scalar (`type Celsius float64`), with the basic
    /// type underneath — what `new(Celsius)` allocates the zero of.
    scalar_defined: HashMap<String, String>,
    /// Names declared generic (`func F[…]` / `type T[…]`) — enables telling an
    /// instantiation `F[int](…)` apart from an index expression `xs[i]`.
    generic_names: HashSet<String>,
    /// True while parsing a control-clause header (`if`/`for`/`switch` init and
    /// condition), where a `{` starts the body — so a bare `T{…}` / `pkg.T{…}`
    /// composite literal is suppressed (Go's `exprLev` rule; use parens to force
    /// one). Reset to `false` inside parentheses and the composite's own braces.
    no_composite: bool,
    /// Anonymous struct types encountered (`struct{…}` in a type or literal
    /// position), keyed by a canonical name synthesized from their fields, so an
    /// identical shape shares one type. Merged into the program's declared types.
    anon_structs: HashMap<String, (Vec<Param>, Vec<String>)>,
    /// Anonymous interface types with a method set (`interface{ Unwrap() error }`
    /// in a type-assertion or type-switch position), keyed by the canonical name
    /// [`iface_name`] builds, so an identical method set shares one type. Merged
    /// into the program's interface declarations.
    anon_interfaces: HashMap<String, Vec<String>>,
    /// `type T struct{…}` / `type I interface{…}` written inside a function
    /// body, hoisted to the program's declarations — which is where the compiler
    /// reads every type from — as they are parsed.
    local_types: Vec<StructDecl>,
    local_interfaces: Vec<InterfaceDecl>,
    /// Defined types over a non-struct, non-interface base — `type Weekday int`,
    /// `type mySlice []int` — as name → the base type as written. A defined type
    /// is a *distinct* type in Go with the same representation as its base, so
    /// go-rs carries the name only where it is observable: `%T`, `%#v` and method
    /// dispatch.
    defined: HashMap<String, String>,
    /// Integer constants by name — every top-level `const` (pre-scanned, so a
    /// use may precede the declaration) plus the local ones in scope — so an
    /// array length written as a constant expression (`[MaxCase]rune`,
    /// `[N*2]int`) folds to the `[N]T` value type instead of decaying to `[]T`.
    int_consts: HashMap<String, i128>,
    /// [`Program::untyped_consts`], collected as `const` statements parse.
    untyped_consts: Vec<(String, u32)>,
    /// The type parameters of the generic function being parsed whose
    /// constraint has a composite core type (`S ~[]E`, `M ~map[K]V`), as
    /// name → that core type. Generics are erased, so a composite literal of
    /// the parameter (`S{}`, as `slices.Clone` writes one) is a literal of its
    /// core type.
    type_param_cores: HashMap<String, String>,
    /// Every type parameter in scope in the function being parsed.
    type_params: Vec<String>,
    /// The names the file's imports bind (`strings`, or an alias), which is
    /// what tells `pkg.Func[T](…)` 's type arguments apart from an index of a
    /// field `r.handlers["up"](…)`.
    pkg_names: HashSet<String>,
    /// Each import as written: the name it binds, its path, and its line — what
    /// the unused-import check reads.
    imported: Vec<(String, String, u32)>,
    /// Whether finished function bodies are checked against their result lists
    /// (`returns::check`) — on for the program being run, off for packages.
    check_returns: bool,
}

/// The canonical name of an interface type with method set `methods`:
/// `interface{Is;Unwrap}`, methods sorted so the written order does not matter
/// (Go's interface identity ignores it too). An empty method set is the opaque
/// `interface{}` every interface value already erases to.
fn iface_name(methods: &mut Vec<String>) -> String {
    if methods.is_empty() {
        return "interface{}".to_string();
    }
    methods.sort();
    methods.dedup();
    format!("interface{{{}}}", methods.join(";"))
}

/// The token index of the *name* in every type spec, whether written singly
/// (`type T …`) or inside a group (`type ( T … ; U … )`).
///
/// The pre-scans need both forms, and a group's later specs are not preceded by
/// the `type` keyword, so they cannot be found by looking for one.
pub(crate) fn type_spec_positions(tokens: &[Token]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if !matches!(tokens[i].kind, Tok::Type) {
            i += 1;
            continue;
        }
        if !matches!(tokens.get(i + 1).map(|t| &t.kind), Some(Tok::LParen)) {
            if matches!(tokens.get(i + 1).map(|t| &t.kind), Some(Tok::Ident(_))) {
                out.push(i + 1);
            }
            i += 1;
            continue;
        }
        // A group: a spec starts at the first token after the `(` or after the
        // `;` that ended the previous one.
        let mut j = i + 2;
        let mut depth = 1usize;
        let mut at_spec_start = true;
        while j < tokens.len() && depth > 0 {
            match &tokens[j].kind {
                Tok::LParen | Tok::LBracket | Tok::LBrace => {
                    depth += 1;
                    at_spec_start = false;
                }
                Tok::RParen | Tok::RBracket | Tok::RBrace => {
                    depth -= 1;
                    at_spec_start = false;
                }
                Tok::Semi if depth == 1 => at_spec_start = true,
                Tok::Ident(_) if at_spec_start => {
                    out.push(j);
                    at_spec_start = false;
                }
                _ => at_spec_start = false,
            }
            j += 1;
        }
        i = j;
    }
    out
}

/// Resolve Go type aliases (`type A = B`) in the token stream: each alias
/// declaration is removed and every later use of the name is replaced by the
/// tokens of the type it denotes. An alias *is* that type — same identity,
/// same method set, the same `%T` — so after the rewrite the rest of the
/// front end sees only the target, the way the spec defines it. An alias of
/// an alias is resolved through to the end. A name after a `.` is a field,
/// method or another package's member and is left alone. A generic alias
/// (`type A[T any] = …`) is not an alias spec here and stays a parse error.
///
/// Also returns every alias's target tokens, which is where an import used
/// only by an alias (`type B = strings.Builder`) is used.
fn resolve_type_aliases(mut tokens: Vec<Token>) -> (Vec<Token>, Vec<Token>) {
    let kind = |tokens: &[Token], i: usize| tokens.get(i).map(|t| t.kind.clone());
    let mut aliases: HashMap<String, Vec<Token>> = HashMap::new();
    let mut remove: Vec<(usize, usize)> = Vec::new();
    for p in type_spec_positions(&tokens) {
        let (Some(Tok::Ident(name)), Some(Tok::Assign)) = (kind(&tokens, p), kind(&tokens, p + 1))
        else {
            continue;
        };
        // The aliased type runs to the `;` (or the group's `)`) at its own depth.
        let mut end = p + 2;
        let mut depth = 0usize;
        while end < tokens.len() {
            match tokens[end].kind {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RParen | Tok::RBracket | Tok::RBrace if depth == 0 => break,
                Tok::RParen | Tok::RBracket | Tok::RBrace => depth -= 1,
                Tok::Semi if depth == 0 => break,
                _ => {}
            }
            end += 1;
        }
        aliases.insert(name, tokens[p + 2..end].to_vec());
        let through_semi = end + usize::from(matches!(kind(&tokens, end), Some(Tok::Semi)));
        // A lone `type A = B` goes with its keyword; a group member alone.
        let standalone = p > 0 && matches!(tokens[p - 1].kind, Tok::Type);
        remove.push((if standalone { p - 1 } else { p }, through_semi));
    }
    if aliases.is_empty() {
        return (tokens, Vec::new());
    }
    let targets: Vec<Token> = aliases.values().flatten().cloned().collect();
    for (from, to) in remove.into_iter().rev() {
        tokens.drain(from..to);
    }
    // Expand until no alias name is left, bounded so a cycle (`type A = B;
    // type B = A`, which Go rejects) cannot loop forever.
    for _ in 0..=aliases.len() {
        let mut changed = false;
        let mut out = Vec::with_capacity(tokens.len());
        for (i, t) in tokens.iter().enumerate() {
            let after_dot = i > 0 && matches!(tokens[i - 1].kind, Tok::Dot);
            match &t.kind {
                Tok::Ident(n) if !after_dot && aliases.contains_key(n) => {
                    changed = true;
                    out.extend(aliases[n].iter().map(|a| Token {
                        kind: a.kind.clone(),
                        line: t.line,
                    }));
                }
                _ => out.push(t.clone()),
            }
        }
        tokens = out;
        if !changed {
            break;
        }
    }
    (tokens, targets)
}

/// The token index just past an optional `[ … ]` generic type-parameter list at
/// `j`, or `j` itself when there is none.
/// Whether the `[` at `j`, just after a type declaration's name, opens a
/// generic type-parameter list rather than the declaration's slice or array
/// base. A parameter list names a parameter and then its constraint (`[T any]`,
/// `[K comparable, V any]`, `[T ~int | ~float64]`, `[S []E, E any]`); an array
/// length is an expression (`[3]`, `[N]`, `[N*2]`, `[len(x)]`), and a slice
/// has nothing between the brackets. `[P *C]` reads either way, and the spec
/// resolves it as an array length, which this does too.
pub(crate) fn bracket_opens_type_params(tokens: &[Token], j: usize) -> bool {
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    matches!(kind(j), Some(Tok::LBracket))
        && matches!(kind(j + 1), Some(Tok::Ident(_)))
        && matches!(
            kind(j + 2),
            Some(
                Tok::Ident(_)
                    | Tok::Comma
                    | Tok::Tilde
                    | Tok::Interface
                    | Tok::LBracket
                    | Tok::Func
                    | Tok::Chan
                    | Tok::Struct
            )
        )
}

fn skip_type_param_tokens(tokens: &[Token], j: usize) -> usize {
    if !bracket_opens_type_params(tokens, j) {
        return j;
    }
    let mut j = j;
    let mut depth = 0usize;
    while j < tokens.len() {
        match &tokens[j].kind {
            Tok::LBracket => depth += 1,
            Tok::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    j
}

/// The name an import path binds: its last element, or the one before it for a
/// major-version suffix (`math/rand/v2` binds `rand`).
fn package_name_of(path: &str) -> String {
    let mut parts = path.rsplit('/');
    let last = parts.next().unwrap_or(path);
    let versioned =
        last.len() > 1 && last.starts_with('v') && last[1..].bytes().all(|b| b.is_ascii_digit());
    match parts.next() {
        Some(prev) if versioned => prev.to_string(),
        _ => last.to_string(),
    }
}

/// Collect names declared as `type Name <kind>` — `kind` is `Tok::Struct` or
/// `Tok::Interface` — including generic ones (`type Name[T any] struct`), where
/// an optional `[ … ]` type-parameter list sits between the name and the
/// keyword. Struct names enable `Name{…}` composite-literal parsing; interface
/// names give a `[]Name` / `[N]Name` element its nil zero value.
fn scan_type_names(tokens: &[Token], kind: &Tok) -> HashSet<String> {
    let mut names = HashSet::new();
    for p in type_spec_positions(tokens) {
        let Tok::Ident(n) = &tokens[p].kind else {
            continue;
        };
        let j = skip_type_param_tokens(tokens, p + 1);
        if tokens.get(j).map(|t| &t.kind) == Some(kind) {
            names.insert(n.clone());
        }
    }
    names
}

/// Pre-scan `type Name Base` declarations whose base resolves, through other
/// such declarations, to a predeclared scalar type: name → that scalar.
fn scan_scalar_defined(tokens: &[Token]) -> HashMap<String, String> {
    let mut bases = HashMap::new();
    for p in type_spec_positions(tokens) {
        if let (Some(Tok::Ident(n)), Some(Tok::Ident(b))) = (
            tokens.get(p).map(|t| &t.kind),
            tokens.get(p + 1).map(|t| &t.kind),
        ) {
            bases.insert(n.clone(), b.clone());
        }
    }
    let resolve = |name: &String| {
        let mut t = name;
        for _ in 0..=bases.len() {
            match bases.get(t) {
                Some(b) => t = b,
                None => break,
            }
        }
        is_scalar_basic(t).then(|| t.clone())
    };
    bases
        .keys()
        .filter_map(|n| Some((n.clone(), resolve(n)?)))
        .collect()
}

/// Collect the names of generic declarations: `func Name[…]` (with or without a
/// method receiver) and `type Name[…]`. Used to erase type arguments at use
/// sites without mistaking them for indexing.
fn scan_generic_names(tokens: &[Token]) -> HashSet<String> {
    let mut names = HashSet::new();
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].kind {
            Tok::Type => {
                // `type Name [` …
                if let Some(Tok::Ident(n)) = kind(i + 1) {
                    if bracket_opens_type_params(tokens, i + 2) {
                        names.insert(n.clone());
                    }
                }
            }
            Tok::Func => {
                // Skip an optional method receiver `( … )` to reach the name.
                let mut j = i + 1;
                if matches!(kind(j), Some(Tok::LParen)) {
                    let mut depth = 0;
                    while j < tokens.len() {
                        match &tokens[j].kind {
                            Tok::LParen => depth += 1,
                            Tok::RParen => {
                                depth -= 1;
                                if depth == 0 {
                                    j += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                }
                if let (Some(Tok::Ident(n)), Some(Tok::LBracket)) = (kind(j), kind(j + 1)) {
                    names.insert(n.clone());
                }
            }
            _ => {}
        }
        i += 1;
    }
    names
}

impl Parser {
    // ── token cursor ───────────────────────────────────────────────────────

    fn peek(&self) -> &Tok {
        &self.tokens[self.pos].kind
    }

    /// The token `n` positions ahead (`0` is the current one).
    fn peek_at(&self, n: usize) -> &Tok {
        self.tokens
            .get(self.pos + n)
            .map(|t| &t.kind)
            .unwrap_or(&Tok::Eof)
    }

    fn peek2(&self) -> &Tok {
        self.tokens
            .get(self.pos + 1)
            .map(|t| &t.kind)
            .unwrap_or(&Tok::Eof)
    }

    fn line(&self) -> u32 {
        self.tokens[self.pos].line
    }

    /// The label of a `break label` / `continue label`, when one follows on the
    /// same line. Go's semicolon insertion ends the statement at the newline, so
    /// an identifier on the *next* line is a new statement and not a label.
    fn opt_label(&mut self) -> Option<String> {
        let Tok::Ident(name) = self.peek().clone() else {
            return None;
        };
        if self.tokens[self.pos].line != self.tokens[self.pos.saturating_sub(1)].line {
            return None;
        }
        self.advance();
        Some(name)
    }

    /// Whether the cursor sits on `label:` introducing a labeled statement — an
    /// identifier followed by a colon. Distinguished from `x := …` by the colon
    /// standing alone, and from a `case`/`default` label by those being their own
    /// tokens.
    fn at_label(&self) -> bool {
        matches!(self.peek(), Tok::Ident(_))
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(Tok::Colon)
            )
    }

    fn advance(&mut self) -> Tok {
        let t = self.tokens[self.pos].kind.clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    /// Consume the token if it matches `kind`; return whether it did.
    fn eat(&mut self, kind: &Tok) -> bool {
        if self.peek() == kind {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &Tok) -> Result<(), String> {
        if self.peek() == kind {
            self.advance();
            Ok(())
        } else {
            Err(format!(
                "go-rs: expected `{kind}`, found `{}` on line {}",
                self.peek(),
                self.line()
            ))
        }
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.advance() {
            Tok::Ident(s) => Ok(s),
            other => Err(format!(
                "go-rs: expected identifier, found `{other}` on line {}",
                self.line()
            )),
        }
    }

    /// Skip any run of statement-terminating semicolons (ASI-inserted or explicit).
    fn skip_semis(&mut self) {
        while matches!(self.peek(), Tok::Semi) {
            self.advance();
        }
    }

    // ── top level ──────────────────────────────────────────────────────────

    fn program(&mut self) -> Result<Program, String> {
        self.skip_semis();
        self.expect(&Tok::Package)?;
        let package = self.ident()?;
        self.check_returns = package == "main";
        self.skip_semis();

        let mut imports = Vec::new();
        while matches!(self.peek(), Tok::Import) {
            self.advance();
            self.parse_import(&mut imports)?;
            self.skip_semis();
        }

        let mut types = Vec::new();
        let mut interfaces = Vec::new();
        let mut main = Vec::new();
        // Package-level `var`/`const` declarations, collected separately so
        // `func main` (which sets the main body) does not overwrite them; they
        // are prepended to the main body, in initialization order, to run first.
        let mut globals = Vec::new();
        let mut funcs = Vec::new();
        let mut init_calls = Vec::new();
        while !matches!(self.peek(), Tok::Eof) {
            match self.peek() {
                Tok::Func => {
                    let (mut f, has_body) = self.func_decl()?;
                    if !has_body {
                        // A declaration without a body names a function
                        // implemented outside Go. In a program that is a
                        // build error, as it is for `go`; in a package it is
                        // one the host supplies (`maps.clone`, see
                        // `pkg::INTRINSICS`), so there is nothing to declare.
                        if package == "main" {
                            return Err(format!(
                                "go-rs: missing function body for `{}` on line {}",
                                f.name, f.line
                            ));
                        }
                        self.skip_semis();
                        continue;
                    }
                    if f.name == "main" && f.receiver.is_none() {
                        main = f.body;
                    } else if f.name == "init" && f.receiver.is_none() {
                        // A package may declare any number of `init` functions;
                        // none can be named or called, so each gets a unique
                        // name and one call, in source order, after the
                        // package-level variables are initialized.
                        f.name = format!("init${}", init_calls.len() + 1);
                        init_calls.push(Stmt::ExprStmt(Expr::Call {
                            func: Box::new(Expr::Ident(f.name.clone())),
                            args: Vec::new(),
                            spread: false,
                            line: f.line,
                        }));
                        funcs.push(f);
                    } else {
                        funcs.push(f);
                    }
                }
                Tok::Type => {
                    for td in self.type_decl()? {
                        match td {
                            TypeDecl::Struct(s) => types.push(s),
                            TypeDecl::Interface(i) => interfaces.push(i),
                        }
                    }
                }
                Tok::Var => globals.push(self.stmt()?),
                Tok::Const => globals.push(self.stmt()?),
                other => {
                    return Err(format!(
                        "go-rs: expected `func` or `type` at top level, found `{other}` on line {}",
                        self.line()
                    ))
                }
            }
            self.skip_semis();
        }

        // Package initialization: the package-level variables in dependency
        // order, then every `init` function in source order, then `main`.
        let mut globals = init_order(globals, &funcs);
        globals.extend(init_calls);
        globals.extend(main);
        let main = globals;

        // Types declared inside a function body. Go scopes them to their block;
        // go-rs hoists them, which is right for everything the name is
        // observable through (`%T` prints `main.T` either way) and wrong only if
        // two functions declare *different* types under one name.
        types.append(&mut self.local_types);
        interfaces.append(&mut self.local_interfaces);
        // Register anonymous struct types (`struct{…}` used as a type or literal)
        // so the compiler can zero-fill and field-access them.
        for (name, (fields, embedded)) in std::mem::take(&mut self.anon_structs) {
            types.push(StructDecl {
                name,
                fields,
                embedded,
                type_params: Vec::new(),
            });
        }
        // Register anonymous interface types (`interface{ Unwrap() error }` in a
        // type-assertion or type-switch position) so the compiler can test a
        // value's method set against them.
        for (name, methods) in std::mem::take(&mut self.anon_interfaces) {
            interfaces.push(InterfaceDecl {
                name,
                methods,
                embeds: Vec::new(),
            });
        }

        if package == "main" {
            self.check_imports_used()?;
        }

        let mut defined: Vec<(String, String)> = self.defined.drain().collect();
        defined.sort();
        Ok(Program {
            package,
            imports,
            import_names: self
                .imported
                .iter()
                .map(|(name, path, _)| (name.clone(), path.clone()))
                .collect(),
            types,
            interfaces,
            main,
            funcs,
            defined,
            untyped_consts: std::mem::take(&mut self.untyped_consts),
            instances: std::mem::take(&mut self.instances),
        })
    }

    /// Go rejects an import the file never refers to. The name counts as used
    /// by any `name.` in the source — a selector, or a qualified type — so a
    /// shadowing local can only hide an unused import, never reject a valid one.
    fn check_imports_used(&self) -> Result<(), String> {
        for (name, path, line) in &self.imported {
            let names_pkg = |w: &[Token]| matches!((&w[0].kind, &w[1].kind), (Tok::Ident(n), Tok::Dot) if n == name);
            let used = self.tokens.windows(2).any(names_pkg)
                || self.alias_targets.windows(2).any(names_pkg);
            if !used {
                return Err(format!(
                    "go-rs: \"{path}\" imported and not used (line {line})"
                ));
            }
        }
        Ok(())
    }

    /// The constant integer value of `e` under the constants in scope.
    fn const_int(&self, e: &Expr) -> Option<i64> {
        const_int_of(e, &self.int_consts)
    }

    /// Record the integer value of each constant a `const` statement declares
    /// (a `Stmt::Var`, or a `Stmt::Block` of them for a group). A constant
    /// whose value does not fold — a string, a float, a name not yet known —
    /// is skipped. Returns whether anything new was learned.
    fn record_int_consts(&mut self, s: &Stmt) -> bool {
        match s {
            Stmt::Var {
                name,
                init: Some(e),
                ..
            } => match const_int_wide(e, &self.int_consts) {
                Some(v) if self.int_consts.get(name) != Some(&v) => {
                    self.int_consts.insert(name.clone(), v);
                    true
                }
                _ => false,
            },
            // Every statement is recorded — not `any`, which would stop at the
            // first that folds.
            Stmt::Block(ss) => ss.iter().filter(|s| self.record_int_consts(s)).count() > 0,
            _ => false,
        }
    }

    /// Replace each initializer of a `const` statement whose run-time `i64`
    /// evaluation would wrap with its exact value ([`exact_const_literal`]).
    /// It runs after [`Parser::record_int_consts`], which has to see the
    /// expression and not the literal: the literal of `1<<64 - 1` is the bit
    /// pattern `-1`, and a later `big >> 1` must fold from the exact value.
    fn fold_exact_consts(&self, s: &mut Stmt) {
        match s {
            Stmt::Var { init: Some(e), .. } => {
                if let Some(lit) = exact_const_literal(e, &self.int_consts) {
                    *e = lit;
                }
            }
            Stmt::Block(ss) => ss.iter_mut().for_each(|s| self.fold_exact_consts(s)),
            _ => {}
        }
    }

    /// Seed [`Parser::int_consts`] with the exported integer constants of
    /// every vendored package the file imports, as `name.Const` under the name
    /// the import binds, so an array length written `[utf8.UTFMax]byte` folds
    /// to `[4]byte` the way a local constant does. Each package is parsed in
    /// isolation, so its constants are not otherwise known here. The import
    /// clause is read with the real import grammar and the position and the
    /// import bookkeeping are restored afterwards.
    fn seed_imported_consts(&mut self) {
        let saved = (self.pos, self.imported.len(), self.pkg_names.clone());
        self.skip_semis();
        let mut paths = Vec::new();
        if self.eat(&Tok::Package) && self.ident().is_ok() {
            self.skip_semis();
            while self.eat(&Tok::Import) {
                if self.parse_import(&mut paths).is_err() {
                    break;
                }
                self.skip_semis();
            }
        }
        let bound: Vec<(String, String)> = self
            .imported
            .drain(saved.1..)
            .map(|(name, path, _)| (name, path))
            .collect();
        self.pos = saved.0;
        self.pkg_names = saved.2;
        for (name, path) in bound {
            for (c, v) in vendored_int_consts(&path) {
                self.int_consts.insert(format!("{name}.{c}"), v);
            }
        }
    }

    /// Fill [`Parser::int_consts`] from every top-level `const` declaration,
    /// ahead of the program walk, so an array length may name a constant
    /// declared later in the file (or in a later file of the package). The
    /// declarations are re-evaluated until nothing new folds, which settles a
    /// constant defined in terms of one declared after it. A declaration that
    /// fails to parse here is left for the walk to report in source order.
    fn scan_int_consts(&mut self) {
        let saved = self.pos;
        let mut decls = Vec::new();
        let mut depth = 0usize;
        for i in 0..self.tokens.len() {
            match self.tokens[i].kind {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RParen | Tok::RBracket | Tok::RBrace => depth = depth.saturating_sub(1),
                Tok::Const if depth == 0 => {
                    self.pos = i;
                    if let Ok(s) = self.const_stmt() {
                        decls.push(s);
                    }
                }
                _ => {}
            }
        }
        self.pos = saved;
        // A valid dependency chain settles in at most one pass per declaration.
        // The bound matters for source that declares one name twice with
        // different values (the walk reports that): each pass would otherwise
        // flip the name between them forever.
        for _ in 0..=decls.len() {
            if decls.iter().filter(|s| self.record_int_consts(s)).count() == 0 {
                break;
            }
        }
    }

    /// Fill [`Parser::defined`] by parsing every `type Name <base>` declaration
    /// whose base is neither a struct nor an interface, ahead of the program
    /// walk. Each is parsed with [`Parser::type_decl`] itself, so the base is
    /// read by the real type grammar; a declaration that fails to parse here is
    /// left for the walk to report in source order. The position is restored,
    /// and struct/interface declarations are skipped rather than parsed twice.
    fn scan_defined_types(&mut self) {
        let saved = self.pos;
        for p in type_spec_positions(&self.tokens) {
            // `Name` then anything but `struct` / `interface`, looking past a
            // generic type-parameter list.
            let j = skip_type_param_tokens(&self.tokens, p + 1);
            if matches!(
                self.tokens.get(j).map(|t| &t.kind),
                Some(Tok::Struct) | Some(Tok::Interface) | None
            ) {
                continue;
            }
            self.pos = p;
            let _ = self.type_spec();
        }
        self.pos = saved;
    }

    /// Parse a `type` declaration: one spec, or a parenthesized group of them
    /// (`type ( A int; B struct{…} )`).
    fn type_decl(&mut self) -> Result<Vec<TypeDecl>, String> {
        self.expect(&Tok::Type)?;
        if !self.eat(&Tok::LParen) {
            return Ok(self.type_spec()?.into_iter().collect());
        }
        let mut out = Vec::new();
        self.skip_semis();
        while !matches!(self.peek(), Tok::RParen | Tok::Eof) {
            out.extend(self.type_spec()?);
            self.skip_semis();
        }
        self.expect(&Tok::RParen)?;
        Ok(out)
    }

    /// Parse one type spec — everything after the `type` keyword, or one entry
    /// of a group: `T struct { … }`, `I interface { … }`, or a defined type
    /// `T <base>`. Returns `None` for the defined type, which is recorded in
    /// [`Parser::defined`] rather than declared: it has the same representation
    /// as its base, and the name is carried only where it is observable (`%T`,
    /// `%#v`, method dispatch).
    fn type_spec(&mut self) -> Result<Option<TypeDecl>, String> {
        let name = self.ident()?;
        // Erase a generic type-parameter list: `type Stack[T any] struct{…}`.
        //
        // A `[` after the name is a type-parameter list only when what follows
        // is a parameter name. `type mySlice []int` and `type myArr [3]int`
        // open the *base* type with the same token, and eating those brackets
        // would leave the base as its element type — `mySlice` over `int`.
        let type_params = if bracket_opens_type_params(&self.tokens, self.pos) {
            self.type_param_list()?.1
        } else {
            Vec::new()
        };
        // A defined type over a non-struct base: `type Weekday int`,
        // `type Celsius float64`, `type ID string`. It has no fields and no
        // method set of its own, so it declares nothing the program needs beyond
        // the name — which `%T`, `%#v` and method dispatch do observe, so the
        // name and its base are recorded rather than dropped.
        if !matches!(self.peek(), Tok::Struct | Tok::Interface) {
            let base = self.type_name()?;
            self.defined.insert(name, base);
            return Ok(None);
        }
        match self.peek() {
            Tok::Interface => {
                self.advance();
                let (methods, embeds) = self.interface_body()?;
                Ok(Some(TypeDecl::Interface(InterfaceDecl {
                    name,
                    methods,
                    embeds,
                })))
            }
            _ => {
                self.expect(&Tok::Struct)?;
                let (fields, embedded) = self.struct_field_list()?;
                Ok(Some(TypeDecl::Struct(StructDecl {
                    name,
                    fields,
                    embedded,
                    type_params,
                })))
            }
        }
    }

    /// Parse an interface body `{ … }` into its method set, each entry encoded by
    /// [`method_sig`], and the names it embeds. The `interface` keyword is
    /// already consumed; the opening `{` is the current token.
    ///
    /// An element is a method (`name(params) results`), an embedded interface
    /// (`RuneReader`, `io.Reader`: a lone, possibly qualified, name), or a
    /// generic type-constraint term (`~int | ~float64`). A lone name is
    /// recorded either way — one naming no interface (`int`, `comparable`)
    /// contributes no methods when the linker folds embeds in. Any other
    /// constraint term is erased.
    fn interface_body(&mut self) -> Result<(Vec<String>, Vec<String>), String> {
        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        let mut methods = Vec::new();
        let mut embeds = Vec::new();
        let ends_element =
            |t: Option<&Token>| matches!(t.map(|t| &t.kind), Some(Tok::Semi | Tok::RBrace));
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek2(), Tok::LParen) {
                let name = self.ident()?;
                self.expect(&Tok::LParen)?;
                let arity = self.skip_param_list()?;
                let results = self.result_types()?;
                methods.push(method_sig(&name, arity, &results));
            } else if let Tok::Ident(first) = self.peek().clone() {
                let at = self.pos;
                if ends_element(self.tokens.get(at + 1)) {
                    embeds.push(first);
                } else if let (Some(Tok::Dot), Some(Tok::Ident(second)), true) = (
                    self.tokens.get(at + 1).map(|t| &t.kind),
                    self.tokens.get(at + 2).map(|t| &t.kind),
                    ends_element(self.tokens.get(at + 3)),
                ) {
                    embeds.push(format!("{first}.{second}"));
                }
            }
            // Skip to the end of the element (a constraint term including `~`,
            // `|`, and bracketed types — a method's results are already parsed).
            while !matches!(self.peek(), Tok::Semi | Tok::RBrace | Tok::Eof) {
                self.advance();
            }
            self.skip_semis();
        }
        self.expect(&Tok::RBrace)?;
        Ok((methods, embeds))
    }

    /// Consume an already-opened interface-method parameter list and return how
    /// many parameters it declares — the top-level comma count plus one, which is
    /// right whether the parameters are named (`a, b error`) or bare types
    /// (`error, error`). Their types are not recorded (see [`method_sig`]).
    fn skip_param_list(&mut self) -> Result<usize, String> {
        let mut depth = 1;
        let mut commas = 0;
        let mut empty = true;
        loop {
            match self.advance() {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RBracket | Tok::RBrace => depth -= 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Comma if depth == 1 => {
                    commas += 1;
                    empty = false;
                }
                Tok::Eof => return Err("go-rs: unterminated `(` in interface method".to_string()),
                _ => empty = false,
            }
        }
        Ok(if empty { 0 } else { commas + 1 })
    }

    /// Parse an interface method's result list: nothing, one type, or a
    /// parenthesized `(T, U)` list.
    fn result_types(&mut self) -> Result<Vec<String>, String> {
        if matches!(self.peek(), Tok::Semi | Tok::RBrace | Tok::Eof) {
            return Ok(Vec::new());
        }
        // An interface method's results are a function's results — including the
        // *named* form Go's own stdlib writes them in (`Write(p []byte) (n int,
        // err error)`). Reading them as bare types made the name a type and the
        // type a syntax error, which is what stopped `io` from being vendored.
        // The names carry no meaning in a method set, so they are dropped here.
        Ok(self.results()?.into_iter().map(|(_, ty)| ty).collect())
    }

    /// Parse a `{ field-decls }` struct body into its fields and the names of
    /// the embedded ones. The `struct` keyword is already consumed; the opening
    /// `{` is the current token.
    fn struct_field_list(&mut self) -> Result<(Vec<Param>, Vec<String>), String> {
        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        let mut fields = Vec::new();
        let mut embedded = Vec::new();
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            // An embedded field is a bare type with no name: `struct { Base }`.
            // Its field name is the type's own name (the last component of a
            // qualified one), which is what promotion later reads through.
            if let Some(ty) = self.embedded_field()? {
                let bare = instance_base(ty.trim_start_matches('*'));
                let name = bare.rsplit('.').next().unwrap_or(bare).to_string();
                embedded.push(name.clone());
                fields.push(Param { name, ty });
                self.skip_semis();
                continue;
            }
            // One or more field names sharing a type: `x, y int`.
            let mut names = vec![self.ident()?];
            while self.eat(&Tok::Comma) {
                names.push(self.ident()?);
            }
            let ty = self.type_name()?;
            // A field tag (`json:"…"`) is accepted and ignored.
            if matches!(self.peek(), Tok::Str(_)) {
                self.advance();
            }
            for n in names {
                fields.push(Param {
                    name: n,
                    ty: ty.clone(),
                });
            }
            self.skip_semis();
        }
        self.expect(&Tok::RBrace)?;
        Ok((fields, embedded))
    }

    /// An embedded field at the current position — `Base`, `pkg.Base`, or
    /// `*Base` with no field name — consumed and returned as its type text
    /// (an embedded pointer with its `*`).
    /// Returns `None` (consuming nothing) if this is an ordinary named field.
    fn embedded_field(&mut self) -> Result<Option<String>, String> {
        // `*T` can only be an embedded pointer here; a named field would have
        // its name first.
        let star = matches!(self.peek(), Tok::Star);
        let base = if star { 1 } else { 0 };
        let Tok::Ident(_) = self.peek_at(base) else {
            return Ok(None);
        };
        // A qualified type takes two more tokens (`.` `Ident`); the field ends
        // where the type ends, so what follows must close the declaration.
        let qualified = matches!(self.peek_at(base + 1), Tok::Dot);
        let after = if qualified { base + 3 } else { base + 1 };
        // `struct { node[T] }` — an embedded generic type keeps its name and
        // drops its type arguments, as every reference to one does.
        let instantiated = matches!(self.peek_at(after), Tok::LBracket);
        let end = if instantiated {
            self.after_bracket_group(self.pos + after)
                .unwrap_or(&Tok::Eof)
        } else {
            self.peek_at(after)
        };
        if !matches!(end, Tok::Semi | Tok::RBrace | Tok::Str(_)) {
            return Ok(None);
        }
        if star {
            self.advance();
        }
        let mut ty = self.ident()?;
        if qualified {
            self.expect(&Tok::Dot)?;
            ty.push('.');
            ty.push_str(&self.ident()?);
        }
        if instantiated {
            self.skip_type_brackets()?;
        }
        // A field tag (`json:"…"`) is accepted and ignored.
        if matches!(self.peek(), Tok::Str(_)) {
            self.advance();
        }
        // An embedded pointer keeps its `*`: its zero value is nil, and it
        // promotes the pointer-receiver methods into the value's method set.
        Ok(Some(if star { format!("*{ty}") } else { ty }))
    }

    /// Parse an anonymous `struct{ … }` type (the `struct` keyword is the current
    /// token), register it under a canonical name synthesized from its fields,
    /// and return that name. Identical shapes share one type.
    fn anon_struct_type(&mut self) -> Result<String, String> {
        self.expect(&Tok::Struct)?;
        let (fields, embedded) = self.struct_field_list()?;
        let inner = fields
            .iter()
            .map(|f| format!("{} {}", f.name, f.ty))
            .collect::<Vec<_>>()
            .join("; ");
        let name = format!("struct{{{inner}}}");
        self.anon_structs
            .entry(name.clone())
            .or_insert((fields, embedded));
        Ok(name)
    }

    /// Consume a `[ … ]` bracket group (type parameters `[T any, U comparable]`
    /// or type arguments `[int, string]`) and discard it — generics are erased.
    /// The opening `[` must be the current token.
    /// The token immediately after the `[ … ]` bracket group that starts at the
    /// current position (which must be `[`), or `None` if unbalanced. Used to
    /// tell a generic instantiation (`f[T](` / `T[U]{`) from an index (`xs[i]`).
    fn bracket_group_next(&self) -> Option<&Tok> {
        self.after_bracket_group(self.pos)
    }

    /// The token after the balanced `[ … ]` group opening at token `i`.
    fn after_bracket_group(&self, mut i: usize) -> Option<&Tok> {
        let mut depth = 0;
        loop {
            match self.tokens.get(i).map(|t| &t.kind)? {
                Tok::LBracket => depth += 1,
                Tok::RBracket => {
                    depth -= 1;
                    if depth == 0 {
                        return self.tokens.get(i + 1).map(|t| &t.kind);
                    }
                }
                Tok::Eof => return None,
                _ => {}
            }
            i += 1;
        }
    }

    /// The identifiers written directly inside the first `[ … ]` of the tokens
    /// `from..to` — the type parameters a method receiver `*Stack[T]` or
    /// `Pair[K, V]` names.
    fn bracket_idents(&self, from: usize, to: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        for t in &self.tokens[from.min(to)..to.min(self.tokens.len())] {
            match &t.kind {
                Tok::LBracket => depth += 1,
                Tok::RBracket => depth = depth.saturating_sub(1),
                Tok::Ident(n) if depth == 1 => out.push(n.clone()),
                _ => {}
            }
        }
        out
    }

    /// A type-argument list `[T1, T2]`, its types as written.
    fn type_args(&mut self) -> Result<Vec<String>, String> {
        self.expect(&Tok::LBracket)?;
        let mut out = Vec::new();
        while !matches!(self.peek(), Tok::RBracket | Tok::Eof) {
            out.push(self.type_name()?);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(&Tok::RBracket)?;
        Ok(out)
    }

    fn skip_type_brackets(&mut self) -> Result<(), String> {
        self.expect(&Tok::LBracket)?;
        let mut depth = 1;
        while depth > 0 {
            match self.advance() {
                Tok::LBracket => depth += 1,
                Tok::RBracket => depth -= 1,
                Tok::Eof => return Err("go-rs: unterminated `[` in type parameters".to_string()),
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_import(&mut self, imports: &mut Vec<String>) -> Result<(), String> {
        // `import "path"` or `import ( "a"; "b" )`.
        if self.eat(&Tok::LParen) {
            self.skip_semis();
            while !matches!(self.peek(), Tok::RParen) {
                imports.push(self.import_path()?);
                self.skip_semis();
            }
            self.expect(&Tok::RParen)?;
        } else {
            imports.push(self.import_path()?);
        }
        Ok(())
    }

    fn import_path(&mut self) -> Result<String, String> {
        let alias = match self.peek() {
            Tok::Ident(a) => {
                let a = a.clone();
                self.advance();
                Some(a)
            }
            _ => None,
        };
        match self.advance() {
            Tok::Str(s) => {
                let name = alias.unwrap_or_else(|| package_name_of(&s));
                if name != "_" {
                    self.imported.push((name.clone(), s.clone(), self.line()));
                }
                self.pkg_names.insert(name);
                Ok(s)
            }
            other => Err(format!(
                "go-rs: expected import path string, found `{other}` on line {}",
                self.line()
            )),
        }
    }

    fn func_decl(&mut self) -> Result<(Func, bool), String> {
        let line = self.line();
        self.expect(&Tok::Func)?;
        // Optional method receiver: `func (r T) name(...)`, or the unnamed form
        // `func (T) name(...)` / `func (*T) name(...)` a method that ignores its
        // receiver may write. An unnamed receiver gets a placeholder name the
        // body cannot refer to.
        let mut receiver_params: Vec<String> = Vec::new();
        let receiver = if matches!(self.peek(), Tok::LParen) {
            self.advance();
            // The receiver is unnamed when the type is all that stands before
            // the `)`: `*T`, `T`, or `pkg.T`.
            let unnamed = match self.peek() {
                Tok::Star => true,
                Tok::Ident(_) => match self.peek2() {
                    Tok::RParen => true,
                    Tok::Dot => matches!(self.peek_at(3), Tok::RParen),
                    // `func (Ptr[T]) kind()`
                    Tok::LBracket => {
                        matches!(self.after_bracket_group(self.pos + 1), Some(Tok::RParen))
                    }
                    _ => false,
                },
                _ => false,
            };
            let rname = if unnamed {
                "$recv".to_string()
            } else {
                self.ident()?
            };
            let rstart = self.pos;
            let rty = self.type_name()?;
            receiver_params = self.bracket_idents(rstart, self.pos);
            self.expect(&Tok::RParen)?;
            Some(Param {
                name: rname,
                ty: rty,
            })
        } else {
            None
        };
        let name = self.ident()?;
        // Erase a generic type-parameter list: `func F[T any](…)`, keeping only
        // the composite core types a `T{…}` literal in the body needs.
        let (cores, own_params) = if matches!(self.peek(), Tok::LBracket) {
            self.type_param_list()?
        } else {
            (HashMap::new(), Vec::new())
        };
        let type_params = if receiver.is_some() {
            receiver_params
        } else {
            own_params
        };
        let inference = match receiver.is_none() && !type_params.is_empty() {
            true => Inference {
                params: self.written_params(),
                cores: cores.clone().into_iter().collect(),
            },
            false => Inference::default(),
        };
        let outer = std::mem::replace(&mut self.type_param_cores, cores);
        self.type_params.clone_from(&type_params);
        let rest = self.func_rest();
        self.type_params.clear();
        self.type_param_cores = outer;
        let (params, variadic, result_names, results, body) = rest?;
        if let (true, Some(b)) = (self.check_returns, &body) {
            crate::returns::check(&results, &result_names, b)
                .map_err(|e| format!("go-rs: {e} in function `{name}` (line {line})"))?;
        }
        let has_body = body.is_some();
        let func = Func {
            name,
            receiver,
            params,
            variadic,
            results,
            result_names,
            body: body.unwrap_or_default(),
            line,
            type_params,
            inference,
        };
        Ok((func, has_body))
    }

    /// The types of the parameter list at the current position, which is left
    /// unconsumed, with the type arguments they are written with.
    fn written_params(&mut self) -> Vec<String> {
        let save = self.pos;
        self.keep_targs = true;
        let params = match self.eat(&Tok::LParen) {
            true => self.params().map(|(params, _)| params).unwrap_or_default(),
            false => Vec::new(),
        };
        self.keep_targs = false;
        self.pos = save;
        params.into_iter().map(|p| p.ty).collect()
    }

    /// A function declaration after its name and type parameters: the
    /// signature, then the body — `None` for a declaration without one
    /// (`func clone(m any) any`), which the spec allows for a function
    /// implemented outside Go.
    #[allow(clippy::type_complexity)]
    fn func_rest(
        &mut self,
    ) -> Result<
        (
            Vec<Param>,
            bool,
            Vec<String>,
            Vec<String>,
            Option<Vec<Stmt>>,
        ),
        String,
    > {
        self.expect(&Tok::LParen)?;
        let (params, variadic) = self.params()?;
        self.expect(&Tok::RParen)?;
        let (result_names, results): (Vec<String>, Vec<String>) =
            self.results()?.into_iter().unzip();
        let body = if matches!(self.peek(), Tok::Semi | Tok::Eof) {
            None
        } else {
            Some(self.block()?)
        };
        Ok((params, variadic, result_names, results, body))
    }

    /// Parse a function's type-parameter list `[S ~[]E, E any]`, returning the
    /// parameters whose constraint is one composite type (`[]E`, `~[]E`,
    /// `map[K]V`, `~map[K]V`) as name → that core type. Any other constraint
    /// (`any`, `cmp.Ordered`, `~int | ~float64`, an interface) is skipped:
    /// generics are erased, and only a composite literal of the parameter
    /// (`S{}`, as `slices.Clone` writes one) needs to know what it stands for.
    fn type_param_list(&mut self) -> Result<(HashMap<String, String>, Vec<String>), String> {
        let mut cores = HashMap::new();
        self.expect(&Tok::LBracket)?;
        let mut names = Vec::new();
        let mut all_names = Vec::new();
        while !matches!(self.peek(), Tok::RBracket | Tok::Eof) {
            let n = self.ident()?;
            all_names.push(n.clone());
            names.push(n);
            // `[K, V any]` — names sharing the constraint that follows.
            if self.eat(&Tok::Comma) {
                continue;
            }
            let start = self.pos;
            self.eat(&Tok::Tilde);
            let composite = matches!(self.peek(), Tok::LBracket)
                || matches!(self.peek(), Tok::Ident(n) if n == "map");
            let core = if composite {
                self.type_name().ok()
            } else {
                None
            };
            match core {
                Some(core) if matches!(self.peek(), Tok::Comma | Tok::RBracket) => {
                    for n in names.drain(..) {
                        cores.insert(n, core.clone());
                    }
                }
                _ => {
                    self.pos = start;
                    let mut depth = 0usize;
                    loop {
                        match self.peek() {
                            Tok::Comma | Tok::RBracket if depth == 0 => break,
                            Tok::LBracket | Tok::LParen | Tok::LBrace => depth += 1,
                            Tok::RBracket | Tok::RParen | Tok::RBrace => depth -= 1,
                            Tok::Eof => {
                                return Err("go-rs: unterminated `[` in type parameters".to_string())
                            }
                            _ => {}
                        }
                        self.advance();
                    }
                    names.clear();
                }
            }
            self.eat(&Tok::Comma);
        }
        self.expect(&Tok::RBracket)?;
        Ok((cores, all_names))
    }

    /// Parse a parameter list. Supports grouped parameters that share a type
    /// (`a, b int`): names without a trailing type inherit the next typed
    /// group's type, matching Go's rule.
    fn params(&mut self) -> Result<(Vec<Param>, bool), String> {
        let mut params = Vec::new();
        let mut variadic = false;
        if matches!(self.peek(), Tok::RParen) {
            return Ok((params, variadic));
        }
        // A list of bare types — `func newcoro(func(*coro)) *coro`, `func(int,
        // string)` — declares parameters the body cannot name. Each gets a
        // placeholder no identifier can spell.
        if !self.paren_list_is_named() {
            loop {
                if self.eat(&Tok::Ellipsis) {
                    variadic = true;
                }
                let ty = self.type_name()?;
                params.push(Param {
                    name: format!("$arg{}", params.len()),
                    ty,
                });
                if !self.eat(&Tok::Comma) || matches!(self.peek(), Tok::RParen) {
                    break;
                }
            }
            return Ok((params, variadic));
        }
        // Collect (name, optional-type) entries, then back-fill inherited types.
        let mut pending: Vec<(String, Option<String>)> = Vec::new();
        loop {
            let name = self.ident()?;
            // `name ...T` — a variadic parameter; `ty` is the element type.
            let ty = if matches!(self.peek(), Tok::Ellipsis) {
                self.advance();
                variadic = true;
                Some(self.type_name()?)
            } else if self.type_starts() {
                Some(self.type_name()?)
            } else {
                None
            };
            let had_type = ty.is_some();
            pending.push((name, ty));
            if had_type {
                // Flush this group: everyone pending shares the just-read type.
                let t = pending.last().unwrap().1.clone().unwrap();
                for (n, slot) in pending.drain(..) {
                    params.push(Param {
                        name: n,
                        ty: slot.unwrap_or_else(|| t.clone()),
                    });
                }
            }
            if !self.eat(&Tok::Comma) || matches!(self.peek(), Tok::RParen) {
                break;
            }
        }
        // Any trailing un-typed names are an error in real Go; slice 1 defaults
        // them to a dynamic type rather than rejecting.
        for (n, slot) in pending {
            params.push(Param {
                name: n,
                ty: slot.unwrap_or_else(|| "any".to_string()),
            });
        }
        Ok((params, variadic))
    }

    /// Parse a function result signature: nothing, a single type, or a
    /// parenthesized list. Each result is `(name, type)`; `name` is `""` for an
    /// unnamed result. A parenthesized list is *named* iff any identifier in it is
    /// immediately followed by a type (Go requires all-or-none).
    fn results(&mut self) -> Result<Vec<(String, String)>, String> {
        if matches!(self.peek(), Tok::LBrace | Tok::Semi | Tok::Eof) {
            return Ok(Vec::new());
        }
        if self.eat(&Tok::LParen) {
            if self.paren_list_is_named() {
                // Named results share the grammar of a parameter list.
                let (params, _) = self.params()?;
                self.expect(&Tok::RParen)?;
                return Ok(params.into_iter().map(|p| (p.name, p.ty)).collect());
            }
            let mut out = Vec::new();
            while !matches!(self.peek(), Tok::RParen) {
                out.push((String::new(), self.type_name()?));
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect(&Tok::RParen)?;
            Ok(out)
        } else {
            Ok(vec![(String::new(), self.type_name()?)])
        }
    }

    /// Whether the parenthesized list starting at the current position (just after
    /// its `(`) is a *named* list: some `Ident` is immediately followed by a token
    /// that begins a type (so the ident is a name, not a type).
    fn paren_list_is_named(&self) -> bool {
        let mut i = self.pos;
        let mut depth = 1;
        while i < self.tokens.len() {
            match &self.tokens[i].kind {
                Tok::LParen | Tok::LBracket => depth += 1,
                Tok::RParen if depth == 1 => break,
                Tok::RParen | Tok::RBracket => depth -= 1,
                // `map` is a predeclared identifier, not a keyword, so a
                // `map[K]V` *type* looks like a name followed by a type start.
                // Skipping it is what keeps `(map[string]int, error)` an
                // unnamed result list.
                Tok::Ident(n) if n == "map" => {}
                // `*Node[K, V]`, `list.List[T]`, `Pair[A, B]` as bare types: the
                // brackets are type arguments when the type ends with them, and
                // a name never follows `*` or `.`.
                Tok::Ident(_) if depth == 1 && self.is_instantiated_type(i) => {}
                Tok::Ident(_) if depth == 1 && self.type_starts_at(i + 1) => return true,
                // `xs ...T` — a named variadic parameter.
                Tok::Ident(_)
                    if depth == 1
                        && matches!(
                            self.tokens.get(i + 1).map(|t| &t.kind),
                            Some(Tok::Ellipsis)
                        ) =>
                {
                    return true
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Whether the identifier at token `i` of a parenthesized list is a type
    /// followed by its type arguments (`Pair[A, B]`) rather than a parameter
    /// name followed by a slice or array type (`xs []int`, `a [3]int`).
    fn is_instantiated_type(&self, i: usize) -> bool {
        if !matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(Tok::LBracket)) {
            return false;
        }
        i > 0 && matches!(self.tokens[i - 1].kind, Tok::Star | Tok::Dot)
            || matches!(
                self.after_bracket_group(i + 1),
                Some(Tok::Comma | Tok::RParen)
            )
    }

    /// True if the current token can begin a type in a parameter/result position.
    fn type_starts(&self) -> bool {
        self.type_starts_at(self.pos)
    }

    fn type_starts_at(&self, pos: usize) -> bool {
        matches!(
            self.tokens.get(pos).map(|t| &t.kind),
            Some(Tok::Ident(_))
                | Some(Tok::LBracket)
                | Some(Tok::Star)
                | Some(Tok::Chan)
                | Some(Tok::Func)
                | Some(Tok::Struct)
                | Some(Tok::Interface)
        )
            // `<-chan T`, a receive-only channel type.
            || (matches!(self.tokens.get(pos).map(|t| &t.kind), Some(Tok::Arrow))
                && matches!(self.tokens.get(pos + 1).map(|t| &t.kind), Some(Tok::Chan)))
    }

    /// Parse a type name. Handles named types (`int`, `string`, `T`, …), slices
    /// (`[]T`), maps (`map[K]V`), and pointers (`*T`) as opaque strings for later
    /// typing.
    fn type_name(&mut self) -> Result<String, String> {
        match self.peek() {
            Tok::LBracket => {
                self.advance();
                // A fixed-size array type `[N]T` keeps its length: `[N]T` is a
                // *value* type in Go and `[]T` a reference one, and the written
                // length is the only thing that tells them apart downstream. A
                // length go-rs cannot fold to a constant (`[...]T` in a type
                // position, or `[n]T` for an `n` this parser does not evaluate)
                // has no name to keep, so it falls back to `[]T` — the older,
                // reference-typed behaviour rather than a wrong length.
                let mut len = None;
                if !matches!(self.peek(), Tok::RBracket) {
                    if matches!(self.peek(), Tok::Ellipsis) {
                        self.advance();
                    } else {
                        let n = self.expr()?;
                        len = self.const_int(&n).filter(|n| *n >= 0);
                    }
                }
                self.expect(&Tok::RBracket)?;
                let elem = self.type_name()?;
                Ok(match len {
                    Some(n) => format!("[{n}]{elem}"),
                    None => format!("[]{elem}"),
                })
            }
            Tok::Star => {
                self.advance();
                Ok(format!("*{}", self.type_name()?))
            }
            // `map[K]V` — `map` is a predeclared ident, not a keyword.
            Tok::Ident(n) if n == "map" => {
                self.advance();
                self.expect(&Tok::LBracket)?;
                let k = self.type_name()?;
                self.expect(&Tok::RBracket)?;
                let v = self.type_name()?;
                Ok(format!("map[{k}]{v}"))
            }
            // `chan T`, and the directional `chan<- T` (send-only) and
            // `<-chan T` (receive-only). go-rs checks no channel direction, so
            // a directional type names the plain `chan T` every reader of a
            // channel's type (`strip_prefix("chan ")`) already understands.
            Tok::Chan => {
                self.advance();
                self.eat(&Tok::Arrow);
                Ok(format!("chan {}", self.type_name()?))
            }
            Tok::Arrow if matches!(self.peek_at(1), Tok::Chan) => {
                self.advance();
                self.advance();
                Ok(format!("chan {}", self.type_name()?))
            }
            // `struct{ … }` — an anonymous struct type (a field type, a
            // `map[K]struct{…}` value, a `chan struct{}` element, …).
            Tok::Struct => self.anon_struct_type(),
            // An inline interface type — `interface{}` (the empty interface, so
            // `var x interface{}` / `[]interface{}` / an `interface{}`
            // parameter), or a method set (`interface{ Unwrap() error }`, how
            // `errors.Is`/`As` walk a wrap chain). An empty method set erases to
            // the one opaque `interface{}` name every interface value carries; a
            // non-empty one is registered under its canonical name so a type
            // assertion against it can test the value's method set.
            Tok::Interface => {
                self.advance();
                let (mut methods, _) = self.interface_body()?;
                let name = iface_name(&mut methods);
                if !methods.is_empty() {
                    self.anon_interfaces.entry(name.clone()).or_insert(methods);
                }
                Ok(name)
            }
            // `func(params) results` — a function type (for function-typed
            // parameters, fields, elements and results). Spelled with its whole
            // signature, `func(string, ...int) (int, error)`, because a call
            // through a value of the type needs it: the parameter types and the
            // variadic flag to pack the operands, the result count to
            // destructure a tuple (`func_sig` reads it back).
            Tok::Func => {
                self.advance();
                self.expect(&Tok::LParen)?;
                let (params, variadic) = self.params()?;
                self.expect(&Tok::RParen)?;
                // Optional results: a single type or a `( … )` list, ending
                // before the next `,`/`)`/`{`/`;`.
                let results: Vec<String> =
                    if matches!(self.peek(), Tok::LParen) || self.type_starts() {
                        self.results()?.into_iter().map(|(_, ty)| ty).collect()
                    } else {
                        Vec::new()
                    };
                let tys: Vec<String> = params.into_iter().map(|p| p.ty).collect();
                Ok(func_type_spelling(&tys, variadic, &results))
            }
            Tok::Ident(_) => {
                let mut name = self.ident()?;
                // A qualified type from an imported package: `pkg.Type`. The
                // linker rewrites the reference to the merged `pkg.Type` name.
                if matches!(self.peek(), Tok::Dot) {
                    self.advance();
                    let field = self.ident()?;
                    name = format!("{name}.{field}");
                }
                // Erase type arguments on a generic type reference: the base name
                // of `Stack[int]` / `Pair[K, V]` is what go-rs types against.
                // Nothing else in a type can put a `[` after a name.
                if matches!(self.peek(), Tok::LBracket) {
                    // An iterator type is its underlying `func(yield func(V) bool)`:
                    // the type arguments are what a call infers from.
                    if matches!(name.as_str(), "iter.Seq" | "iter.Seq2") {
                        let yielded =
                            func_type_spelling(&self.type_args()?, false, &["bool".into()]);
                        return Ok(func_type_spelling(&[yielded], false, &[]));
                    }
                    if self.keep_targs {
                        return Ok(format!("{name}[{}]", self.type_args()?.join(",")));
                    }
                    self.skip_type_brackets()?;
                }
                Ok(name)
            }
            // `[](chan int)`, `chan (<-chan T)` — parentheses only group.
            Tok::LParen => {
                self.advance();
                let ty = self.type_name()?;
                self.expect(&Tok::RParen)?;
                Ok(ty)
            }
            other => Err(format!(
                "go-rs: expected type, found `{other}` on line {}",
                self.line()
            )),
        }
    }

    // ── statements ─────────────────────────────────────────────────────────

    fn block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        // A constant declared in the block goes out of scope at its `}`.
        let outer_consts = self.int_consts.clone();
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            stmts.push(self.stmt()?);
            self.skip_semis();
        }
        self.expect(&Tok::RBrace)?;
        self.int_consts = outer_consts;
        Ok(stmts)
    }

    fn stmt(&mut self) -> Result<Stmt, String> {
        // `label:` before a loop or `switch` — the target a labeled
        // `break`/`continue` names. The label rides on the statement it
        // introduces rather than becoming a statement of its own, because that
        // is the only thing it can attach to.
        if self.at_label() {
            let line = self.line();
            let Tok::Ident(label) = self.advance() else {
                unreachable!("at_label checked the token")
            };
            self.advance(); // `:`
            self.skip_semis();
            // A label may end its block, labeling an empty statement.
            let mut inner = if matches!(self.peek(), Tok::RBrace) {
                Stmt::Block(Vec::new())
            } else {
                self.stmt()?
            };
            // A `for` or `switch` also carries the label, for a labeled
            // `break`/`continue`; any statement can be a `goto` target, which
            // is the position the `Label` marks.
            set_stmt_label(&mut inner, &label);
            return Ok(Stmt::Block(vec![Stmt::Label(label, line), inner]));
        }
        match self.peek() {
            Tok::Var => self.var_stmt(),
            Tok::Const => {
                let mut s = self.const_stmt()?;
                collect_untyped_consts(&s, &mut self.untyped_consts);
                self.record_int_consts(&s);
                self.fold_exact_consts(&mut s);
                Ok(s)
            }
            // `type T …` in a function body. It declares no run-time work, so it
            // lowers to nothing; the declaration itself is hoisted to the
            // program (a defined type goes into `defined` inside `type_decl`).
            Tok::Type => {
                for td in self.type_decl()? {
                    match td {
                        TypeDecl::Struct(s) => self.local_types.push(s),
                        TypeDecl::Interface(i) => self.local_interfaces.push(i),
                    }
                }
                Ok(Stmt::Block(Vec::new()))
            }
            Tok::Return => {
                let line = self.line();
                self.advance();
                let mut vals = Vec::new();
                if !matches!(self.peek(), Tok::Semi | Tok::RBrace) {
                    vals.push(self.expr()?);
                    while self.eat(&Tok::Comma) {
                        vals.push(self.expr()?);
                    }
                }
                Ok(Stmt::Return(vals, line))
            }
            Tok::Break => {
                let line = self.line();
                self.advance();
                Ok(Stmt::Break(line, self.opt_label()))
            }
            Tok::Continue => {
                let line = self.line();
                self.advance();
                Ok(Stmt::Continue(line, self.opt_label()))
            }
            Tok::Goto => {
                let line = self.line();
                self.advance();
                Ok(Stmt::Goto(self.ident()?, line))
            }
            Tok::Fallthrough => {
                let line = self.line();
                self.advance();
                Ok(Stmt::Fallthrough(line))
            }
            Tok::If => self.if_stmt(),
            Tok::For => self.for_stmt(),
            Tok::Go => {
                let line = self.line();
                self.advance();
                let call = self.expr()?;
                Ok(Stmt::Go { call, line })
            }
            Tok::Defer => {
                let line = self.line();
                self.advance();
                let call = self.expr()?;
                Ok(Stmt::Defer { call, line })
            }
            Tok::Select => self.select_stmt(),
            Tok::Switch => self.switch_stmt(),
            Tok::LBrace => Ok(Stmt::Block(self.block()?)),
            _ => self.simple_stmt(),
        }
    }

    fn var_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::Var)?;
        // Grouped form `var ( … )` → a block of single declarations.
        if self.eat(&Tok::LParen) {
            self.skip_semis();
            let mut decls = Vec::new();
            while !matches!(self.peek(), Tok::RParen | Tok::Eof) {
                decls.push(self.var_spec(line)?);
                self.skip_semis();
            }
            self.expect(&Tok::RParen)?;
            return Ok(Stmt::Block(decls));
        }
        self.var_spec(line)
    }

    /// One `name {, name} [type] [= init {, init}]` variable specification.
    ///
    /// Go binds a whole name list per spec. A multi-name spec desugars to one
    /// `Stmt::Var` per name (so each keeps the written type, which drives the
    /// fixed-width narrowing and float-conversion paths), except for the
    /// `var a, b = f()` form — a single multi-value right-hand side — which
    /// reuses the `Stmt::Short` destructuring already built for `a, b := f()`.
    fn var_spec(&mut self, line: u32) -> Result<Stmt, String> {
        let names = self.ident_list()?;
        if names.len() > 1 {
            return self.var_spec_multi(names, line);
        }
        let name = names.into_iter().next().expect("ident_list is non-empty");
        let ty_start = self.pos;
        let (ty, array_len) = self.var_decl_type()?;
        let init = if self.eat(&Tok::Assign) {
            Some(self.expr()?)
        } else {
            self.bare_array_init(&ty, array_len)
                .or_else(|| self.instantiated_zero(ty_start, ty.as_deref()?))
        };
        Ok(Stmt::Var {
            name,
            ty,
            init,
            line,
        })
    }

    /// The `[type]` of a variable specification. A fixed-size array type `[N]T`
    /// is captured specially — its length is returned alongside — so a bare
    /// `var x [N]T` (no initializer) can be zero-filled to N elements: go-rs
    /// models arrays as slices, and the erased size would otherwise be lost.
    fn var_decl_type(&mut self) -> Result<(Option<String>, Option<usize>), String> {
        if !self.type_starts() || matches!(self.peek(), Tok::Assign) {
            return Ok((None, None));
        }
        if matches!(self.peek(), Tok::LBracket) && !matches!(self.peek2(), Tok::RBracket) {
            self.advance(); // `[`
            let array_len = if matches!(self.peek(), Tok::Ellipsis) {
                self.advance();
                None
            } else {
                let n = self.expr()?;
                self.const_int(&n).filter(|n| *n >= 0).map(|n| n as usize)
            };
            self.expect(&Tok::RBracket)?;
            let elem = self.type_name()?;
            // The written type keeps the length, so the variable's static type
            // is the array value type `[N]T` and every copy site fires for it.
            return Ok((
                Some(match array_len {
                    Some(n) => format!("[{n}]{elem}"),
                    None => format!("[]{elem}"),
                }),
                array_len,
            ));
        }
        Ok((Some(self.type_name()?), None))
    }

    /// The zero of an instantiated generic struct type written at token
    /// `start` (`var s Stack[int]`, `new(Stack[int])`): the empty literal, which
    /// records the type arguments the erased `ty` no longer names. `None` for
    /// any other type.
    fn instantiated_zero(&mut self, start: usize, ty: &str) -> Option<Expr> {
        let bracket = self.tokens.get(start + 1).map(|t| &t.kind);
        if !matches!(bracket, Some(Tok::LBracket)) || !self.struct_names.contains(ty) {
            return None;
        }
        let save = std::mem::replace(&mut self.pos, start + 1);
        let targs = self.type_args();
        self.pos = save;
        let lit = Expr::StructLit {
            type_name: ty.to_string(),
            fields: Vec::new(),
        };
        Some(with_targs(lit, targs.ok()?))
    }

    /// Bare `var x [N]T` → an N-element array of the element zero value.
    fn bare_array_init(&self, ty: &Option<String>, array_len: Option<usize>) -> Option<Expr> {
        let (len, t) = (array_len?, ty.as_ref()?);
        let elem = array_elem_ty(t)
            .or_else(|| t.strip_prefix("[]"))
            .unwrap_or(t)
            .to_string();
        Some(Expr::Make {
            is_map: false,
            elem_zero: Box::new(self.zero_value_expr(&elem)),
            elem_ty: elem,
            len: Some(Box::new(Expr::Int(len as i64))),
            cap: None,
        })
    }

    /// The zero-value expression for a written Go type — the one place that
    /// decision is made, so a `make` fill, an array-literal gap and an elided
    /// composite all agree.
    ///
    /// A struct zero is a zero-valued struct (not `0`, which the first `s[i].f =
    /// v` would nil-dereference), a slice or map zero is that type's empty
    /// literal (which prints and measures as empty rather than as the scalar
    /// zero), a fixed-size array zero is an N-element array of its own element's
    /// zero, and everything else is the scalar zero.
    fn zero_value_expr(&self, ty: &str) -> Expr {
        // A defined type's zero value is its base's: `var s mySlice` is a nil
        // slice that prints `[]`, not the scalar zero. (`type` cycles are
        // rejected by Go, so following the chain terminates.)
        if let Some(base) = self.defined.get(ty) {
            if base != ty {
                return self.zero_value_expr(&base.clone());
            }
        }
        if let (Some(elem), Some(n)) = (array_elem_ty(ty), array_len_of(ty)) {
            return Expr::SliceLit {
                elems: (0..n).map(|_| self.zero_value_expr(elem)).collect(),
                elem_ty: elem.to_string(),
                array_len: Some(n),
            };
        }
        // A slice or map zeroes to its typed nil, `[]T(nil)`: it prints `[]` /
        // `map[]`, has length 0, and compares equal to `nil`.
        if ty.starts_with("[]") || split_map_type(ty).is_some() {
            return Expr::Call {
                func: Box::new(Expr::Ident(ty.to_string())),
                args: vec![Expr::Ident("nil".to_string())],
                spread: false,
                line: self.line(),
            };
        }
        if self.struct_names.contains(ty) {
            return Expr::StructLit {
                type_name: ty.to_string(),
                fields: Vec::new(),
            };
        }
        // A pointer, channel, function or interface zeroes to `nil` — so
        // `make([]*T, n)`, `var a [2]error` hold nils, not the integer 0.
        if ty.starts_with('*')
            || ty.starts_with("chan ")
            || ty.starts_with("interface{")
            || matches!(ty, "func" | "error" | "any")
            || ty.starts_with("func(")
            || self.iface_names.contains(ty)
        {
            return Expr::Ident("nil".to_string());
        }
        zero_expr(ty)
    }

    /// `var a, b [T] [= e, f]` — a specification binding several names.
    fn var_spec_multi(&mut self, names: Vec<String>, line: u32) -> Result<Stmt, String> {
        let (ty, array_len) = self.var_decl_type()?;
        let mut values = Vec::new();
        if self.eat(&Tok::Assign) {
            values.push(self.expr()?);
            while self.eat(&Tok::Comma) {
                values.push(self.expr()?);
            }
        }
        // `var a, b = f()` — one multi-value right-hand side destructured over
        // the whole name list, exactly like `a, b := f()`.
        if values.len() == 1 && names.len() > 1 {
            let Some(ty) = ty else {
                return Ok(Stmt::Short {
                    names,
                    values,
                    line,
                });
            };
            // A written type is every name's own, whatever the call returns:
            // `var v, err any = f()` declares two `any`s.
            let tmps: Vec<String> = names.iter().map(|n| format!("$var_{n}")).collect();
            let mut decls = vec![Stmt::Short {
                names: tmps.clone(),
                values,
                line,
            }];
            decls.extend(names.into_iter().zip(tmps).map(|(name, tmp)| Stmt::Var {
                name,
                ty: Some(ty.clone()),
                init: Some(Expr::Ident(tmp)),
                line,
            }));
            return Ok(Stmt::Block(decls));
        }
        if !values.is_empty() && values.len() != names.len() {
            return Err(format!(
                "go-rs: assignment mismatch: {} variables but {} values on line {line}",
                names.len(),
                values.len()
            ));
        }
        let mut values = values.into_iter();
        let decls = names
            .into_iter()
            .map(|name| {
                let init = match values.next() {
                    Some(e) => Some(e),
                    None => self.bare_array_init(&ty, array_len),
                };
                Stmt::Var {
                    name,
                    ty: ty.clone(),
                    init,
                    line,
                }
            })
            .collect();
        Ok(Stmt::Block(decls))
    }

    /// `const NAME [type] = expr` or a grouped `const ( … )` block with `iota`.
    /// A constant is modeled as an (immutable-by-convention) `var`; `iota` is the
    /// spec's index within the block, substituted into the expression, and a spec
    /// with no `= …` inherits the previous spec's expression list.
    fn const_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::Const)?;
        if self.eat(&Tok::LParen) {
            self.skip_semis();
            let mut decls = Vec::new();
            let mut prev: Option<(Option<String>, Vec<Expr>)> = None;
            let mut idx: i64 = 0;
            while !matches!(self.peek(), Tok::RParen | Tok::Eof) {
                let names = self.ident_list()?;
                let ty = if self.type_starts() && !matches!(self.peek(), Tok::Assign) {
                    Some(self.type_name()?)
                } else {
                    None
                };
                let (ty, exprs) = if self.eat(&Tok::Assign) {
                    let mut es = vec![self.expr()?];
                    while self.eat(&Tok::Comma) {
                        es.push(self.expr()?);
                    }
                    (ty, es)
                } else {
                    // Inherit the previous spec's type + expressions (Go's `iota`
                    // repetition rule); `iota` is re-substituted with this index.
                    match &prev {
                        Some((pty, pes)) => (pty.clone(), pes.clone()),
                        None => return Err(format!("go-rs: missing const value on line {line}")),
                    }
                };
                for (name, expr) in names.iter().zip(&exprs) {
                    decls.push(Stmt::Var {
                        name: name.clone(),
                        ty: ty.clone(),
                        init: Some(subst_iota(expr.clone(), idx)),
                        line,
                    });
                }
                prev = Some((ty, exprs));
                idx += 1;
                self.skip_semis();
            }
            self.expect(&Tok::RParen)?;
            return Ok(Stmt::Block(decls));
        }
        // A lone spec: `const NAME, … [type] = expr, …` (iota == 0).
        let names = self.ident_list()?;
        let ty = if self.type_starts() && !matches!(self.peek(), Tok::Assign) {
            Some(self.type_name()?)
        } else {
            None
        };
        self.expect(&Tok::Assign)?;
        let mut inits = vec![self.expr()?];
        while self.eat(&Tok::Comma) {
            inits.push(self.expr()?);
        }
        if names.len() != inits.len() {
            return Err(format!(
                "go-rs: {} const names but {} values on line {line}",
                names.len(),
                inits.len()
            ));
        }
        let mut decls: Vec<Stmt> = names
            .into_iter()
            .zip(inits)
            .map(|(name, init)| Stmt::Var {
                name,
                ty: ty.clone(),
                init: Some(subst_iota(init, 0)),
                line,
            })
            .collect();
        Ok(if decls.len() == 1 {
            decls.remove(0)
        } else {
            Stmt::Block(decls)
        })
    }

    /// Parse `ident {, ident}` — a comma-separated name list.
    fn ident_list(&mut self) -> Result<Vec<String>, String> {
        let mut names = vec![self.ident()?];
        while self.eat(&Tok::Comma) {
            names.push(self.ident()?);
        }
        Ok(names)
    }

    fn if_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::If)?;
        // A `{` in the header starts the body, so suppress bare composite
        // literals while parsing the init/condition.
        let saved = self.no_composite;
        self.no_composite = true;
        // Optional init clause: `if x := f(); cond { … }`.
        let mut init = None;
        let first = self.simple_stmt()?;
        let cond = if self.eat(&Tok::Semi) {
            init = Some(Box::new(first));
            self.expr()?
        } else {
            stmt_into_expr(first, line)?
        };
        self.no_composite = saved;
        let then = self.block()?;
        let els = if self.eat(&Tok::Else) {
            if matches!(self.peek(), Tok::If) {
                vec![self.if_stmt()?]
            } else {
                self.block()?
            }
        } else {
            Vec::new()
        };
        Ok(Stmt::If {
            init,
            cond,
            then,
            els,
            line,
        })
    }

    fn for_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::For)?;

        // `for { … }` — infinite loop.
        if matches!(self.peek(), Tok::LBrace) {
            let body = self.block()?;
            return Ok(Stmt::For {
                label: None,
                init: None,
                cond: None,
                post: None,
                body,
                line,
            });
        }

        // `for [k[, v] :=|= ] range iter { … }` — detected by a `range` keyword
        // in the header (before the block `{`).
        if self.header_has_range() {
            return self.for_range(line);
        }

        // Otherwise a condition-only or three-clause header. Suppress bare
        // composite literals while parsing the header (a `{` starts the body).
        let saved = self.no_composite;
        self.no_composite = true;
        let first = if matches!(self.peek(), Tok::Semi) {
            None
        } else {
            Some(self.simple_stmt()?)
        };

        if self.eat(&Tok::Semi) {
            // Three-clause: `for init; cond; post { … }`.
            let cond = if matches!(self.peek(), Tok::Semi) {
                None
            } else {
                Some(self.expr()?)
            };
            self.expect(&Tok::Semi)?;
            let post = if matches!(self.peek(), Tok::LBrace) {
                None
            } else {
                Some(Box::new(self.simple_stmt()?))
            };
            self.no_composite = saved;
            let body = self.block()?;
            Ok(Stmt::For {
                label: None,
                init: first.map(Box::new),
                cond,
                post,
                body,
                line,
            })
        } else {
            // Condition-only: `for cond { … }`.
            let cond = match first {
                Some(s) => Some(stmt_into_expr(s, line)?),
                None => None,
            };
            self.no_composite = saved;
            let body = self.block()?;
            Ok(Stmt::For {
                label: None,
                init: None,
                cond,
                post: None,
                body,
                line,
            })
        }
    }

    /// True if a `range` keyword appears in the current `for` header (before the
    /// block-opening `{`).
    fn header_has_range(&self) -> bool {
        let mut i = self.pos;
        while let Some(t) = self.tokens.get(i) {
            match t.kind {
                Tok::Range => return true,
                Tok::LBrace | Tok::Semi | Tok::Eof => return false,
                _ => i += 1,
            }
        }
        false
    }

    /// Parse a `for … range` loop header and body.
    fn for_range(&mut self, line: u32) -> Result<Stmt, String> {
        let mut key = None;
        let mut val = None;
        let mut define = false;
        if !matches!(self.peek(), Tok::Range) {
            // `k` or `k, v` then `:=` or `=`.
            let mut names = vec![self.range_name()?];
            if self.eat(&Tok::Comma) {
                names.push(self.range_name()?);
            }
            if self.eat(&Tok::Define) {
                define = true;
            } else if self.eat(&Tok::Assign) {
                define = false;
            } else {
                return Err(format!(
                    "go-rs: expected `:=` or `=` in range clause on line {}",
                    self.line()
                ));
            }
            key = names.first().cloned().flatten();
            val = names.get(1).cloned().flatten();
        }
        self.expect(&Tok::Range)?;
        // The `{` after the range expression opens the body, so suppress bare
        // composite literals while parsing the iterated expression.
        let saved = self.no_composite;
        self.no_composite = true;
        let iter = self.expr()?;
        self.no_composite = saved;
        let body = self.block()?;
        Ok(Stmt::ForRange {
            label: None,
            key,
            val,
            define,
            iter,
            body,
            line,
        })
    }

    /// A range key/value name: an identifier, or `None` for the blank `_`.
    fn range_name(&mut self) -> Result<Option<String>, String> {
        let n = self.ident()?;
        Ok(if n == "_" { None } else { Some(n) })
    }

    /// Parse a `select { case …: …; default: … }` statement.
    fn select_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::Select)?;
        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        let mut cases = Vec::new();
        let mut default = None;
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            let ident_kw = matches!(self.peek(), Tok::Ident(s) if s == "default");
            if ident_kw {
                self.advance();
                self.expect(&Tok::Colon)?;
                default = Some(self.case_body()?);
                continue;
            }
            // `case COMM:`
            if !matches!(self.peek(), Tok::Ident(s) if s == "case") {
                return Err(format!(
                    "go-rs: expected `case` or `default` in select on line {}",
                    self.line()
                ));
            }
            self.advance(); // `case`
            let comm = self.select_comm()?;
            self.expect(&Tok::Colon)?;
            let body = self.case_body()?;
            cases.push(SelectClause { comm, body });
        }
        self.expect(&Tok::RBrace)?;
        Ok(Stmt::Select {
            cases,
            default,
            line,
        })
    }

    fn switch_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        self.expect(&Tok::Switch)?;

        // Optional `init;` then the guard: a tag expression, or a type-switch
        // guard `[v :=] x.(type)`. A `{` in the header opens the case block, so
        // suppress bare composite literals while parsing it.
        let saved = self.no_composite;
        self.no_composite = true;
        let mut init = None;
        let mut guard: Option<Stmt> = None;
        if !matches!(self.peek(), Tok::LBrace) {
            let first = self.simple_stmt()?;
            if self.eat(&Tok::Semi) {
                init = Some(Box::new(first));
                if !matches!(self.peek(), Tok::LBrace) {
                    guard = Some(self.simple_stmt()?);
                }
            } else {
                guard = Some(first);
            }
        }
        self.no_composite = saved;

        // A type switch: the guard is `x.(type)` or `v := x.(type)`.
        if let Some((bind, expr)) = guard.as_ref().and_then(type_switch_guard) {
            return self.type_switch_body(init, bind, expr, line);
        }
        let tag = match guard {
            Some(s) => Some(stmt_into_expr(s, line)?),
            None => None,
        };

        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        let mut cases = Vec::new();
        let mut default = None;
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            if matches!(self.peek(), Tok::Ident(s) if s == "default") {
                self.advance();
                self.expect(&Tok::Colon)?;
                default = Some(self.case_body()?);
                continue;
            }
            if !matches!(self.peek(), Tok::Ident(s) if s == "case") {
                return Err(format!(
                    "go-rs: expected `case` or `default` in switch on line {}",
                    self.line()
                ));
            }
            self.advance(); // `case`
            let mut exprs = vec![self.expr()?];
            while self.eat(&Tok::Comma) {
                exprs.push(self.expr()?);
            }
            self.expect(&Tok::Colon)?;
            let body = self.case_body()?;
            cases.push(SwitchCase { exprs, body });
        }
        self.expect(&Tok::RBrace)?;
        Ok(Stmt::Switch {
            label: None,
            init,
            tag,
            cases,
            default,
            line,
        })
    }

    /// Parse the body of a type switch (its guard already recognized): `{ case
    /// T1, T2: … ; default: … }`, where each case names types.
    fn type_switch_body(
        &mut self,
        init: Option<Box<Stmt>>,
        bind: Option<String>,
        expr: Expr,
        line: u32,
    ) -> Result<Stmt, String> {
        self.expect(&Tok::LBrace)?;
        self.skip_semis();
        let mut cases = Vec::new();
        let mut default = None;
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof) {
            if matches!(self.peek(), Tok::Ident(s) if s == "default") {
                self.advance();
                self.expect(&Tok::Colon)?;
                default = Some(self.case_body()?);
                continue;
            }
            if !matches!(self.peek(), Tok::Ident(s) if s == "case") {
                return Err(format!(
                    "go-rs: expected `case` or `default` in type switch on line {}",
                    self.line()
                ));
            }
            self.advance(); // `case`
            let mut types = vec![self.type_name()?];
            while self.eat(&Tok::Comma) {
                types.push(self.type_name()?);
            }
            self.expect(&Tok::Colon)?;
            let body = self.case_body()?;
            cases.push(TypeSwitchCase { types, body });
        }
        self.expect(&Tok::RBrace)?;
        Ok(Stmt::TypeSwitch {
            init,
            bind,
            expr,
            cases,
            default,
            line,
        })
    }

    /// Parse the communication clause of a select case (before the `:`).
    fn select_comm(&mut self) -> Result<SelectComm, String> {
        // `<-ch` (receive, no bind).
        if matches!(self.peek(), Tok::Arrow) {
            self.advance();
            return Ok(SelectComm::Recv {
                bind: None,
                ok_bind: None,
                chan: self.expr()?,
                define: false,
            });
        }
        let first = self.expr()?;
        // `v, ok := <-ch` — the comma-ok receive, whose `ok` is false when the
        // channel is closed and drained (which makes the case *ready*, so this
        // form is how a select loop learns a channel is finished).
        if matches!(self.peek(), Tok::Comma) {
            self.advance();
            let second = self.expr()?;
            if !matches!(self.peek(), Tok::Define | Tok::Assign) {
                return Err(format!(
                    "go-rs: expected `:=` after `v, ok` in select case, found `{}`",
                    self.peek()
                ));
            }
            let define = matches!(self.peek(), Tok::Define);
            self.advance();
            self.expect(&Tok::Arrow)?;
            let chan = self.expr()?;
            let name = |e: Expr| match e {
                Expr::Ident(n) if n != "_" => Some(n),
                _ => None,
            };
            return Ok(SelectComm::Recv {
                bind: name(first),
                ok_bind: name(second),
                chan,
                define,
            });
        }
        match self.peek() {
            // `v := <-ch` / `v = <-ch` (receive with bind).
            Tok::Define | Tok::Assign => {
                let define = matches!(self.peek(), Tok::Define);
                self.advance();
                self.expect(&Tok::Arrow)?;
                let chan = self.expr()?;
                let bind = match first {
                    Expr::Ident(n) if n != "_" => Some(n),
                    _ => None,
                };
                Ok(SelectComm::Recv {
                    bind,
                    ok_bind: None,
                    chan,
                    define,
                })
            }
            // `ch <- val` (send).
            Tok::Arrow => {
                self.advance();
                Ok(SelectComm::Send {
                    chan: first,
                    val: self.expr()?,
                })
            }
            other => Err(format!(
                "go-rs: expected a channel operation in select case, found `{other}`"
            )),
        }
    }

    /// Parse the statements of a select case/default body (up to the next
    /// `case`/`default`/`}`).
    fn case_body(&mut self) -> Result<Vec<Stmt>, String> {
        self.skip_semis();
        let mut body = Vec::new();
        while !matches!(self.peek(), Tok::RBrace | Tok::Eof)
            && !matches!(self.peek(), Tok::Ident(s) if s == "case" || s == "default")
        {
            body.push(self.stmt()?);
            self.skip_semis();
        }
        Ok(body)
    }

    /// Parse a simple statement: short decl, assignment, inc/dec, or a bare
    /// expression.
    fn simple_stmt(&mut self) -> Result<Stmt, String> {
        let line = self.line();

        // Short variable declaration: `a, b := …`. Look for an ident list
        // followed by `:=`.
        if let Some(names) = self.try_ident_list_define() {
            let mut values = vec![self.expr()?];
            while self.eat(&Tok::Comma) {
                values.push(self.expr()?);
            }
            return Ok(Stmt::Short {
                names,
                values,
                line,
            });
        }

        let target = self.expr()?;
        // Parallel assignment `t0, t1, … = v0, v1, …`.
        if matches!(self.peek(), Tok::Comma) {
            let mut targets = vec![target];
            while self.eat(&Tok::Comma) {
                targets.push(self.expr()?);
            }
            self.expect(&Tok::Assign)?;
            let mut values = vec![self.expr()?];
            while self.eat(&Tok::Comma) {
                values.push(self.expr()?);
            }
            return Ok(Stmt::AssignMulti {
                targets,
                values,
                line,
            });
        }
        match self.peek() {
            // `ch <- val` — channel send.
            Tok::Arrow => {
                self.advance();
                let val = self.expr()?;
                Ok(Stmt::Send {
                    chan: target,
                    val,
                    line,
                })
            }
            Tok::PlusPlus => {
                self.advance();
                Ok(Stmt::IncDec {
                    target,
                    inc: true,
                    line,
                })
            }
            Tok::MinusMinus => {
                self.advance();
                Ok(Stmt::IncDec {
                    target,
                    inc: false,
                    line,
                })
            }
            Tok::Assign
            | Tok::PlusAssign
            | Tok::MinusAssign
            | Tok::StarAssign
            | Tok::SlashAssign
            | Tok::PercentAssign
            | Tok::AmpAssign
            | Tok::PipeAssign
            | Tok::CaretAssign
            | Tok::ShlAssign
            | Tok::ShrAssign
            | Tok::AndNotAssign => {
                let op = match self.advance() {
                    Tok::Assign => AssignOp::Set,
                    Tok::PlusAssign => AssignOp::Add,
                    Tok::MinusAssign => AssignOp::Sub,
                    Tok::StarAssign => AssignOp::Mul,
                    Tok::SlashAssign => AssignOp::Div,
                    Tok::PercentAssign => AssignOp::Mod,
                    Tok::AmpAssign => AssignOp::BitAnd,
                    Tok::PipeAssign => AssignOp::BitOr,
                    Tok::CaretAssign => AssignOp::BitXor,
                    Tok::ShlAssign => AssignOp::Shl,
                    Tok::ShrAssign => AssignOp::Shr,
                    Tok::AndNotAssign => AssignOp::AndNot,
                    _ => unreachable!(),
                };
                let value = self.expr()?;
                Ok(Stmt::Assign {
                    target,
                    op,
                    value,
                    line,
                })
            }
            _ => Ok(Stmt::ExprStmt(target)),
        }
    }

    /// If the tokens at the cursor form `ident {, ident} :=`, consume them and
    /// return the names; otherwise leave the cursor unmoved and return `None`.
    fn try_ident_list_define(&mut self) -> Option<Vec<String>> {
        let start = self.pos;
        let mut names = Vec::new();
        loop {
            match self.peek() {
                Tok::Ident(s) => {
                    names.push(s.clone());
                    self.advance();
                }
                _ => {
                    self.pos = start;
                    return None;
                }
            }
            match self.peek() {
                Tok::Comma => {
                    self.advance();
                }
                Tok::Define => {
                    self.advance();
                    return Some(names);
                }
                _ => {
                    self.pos = start;
                    return None;
                }
            }
        }
    }

    // ── expressions (precedence climbing) ──────────────────────────────────

    fn expr(&mut self) -> Result<Expr, String> {
        self.binary(0)
    }

    fn binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.unary()?;
        while let Some((op, prec)) = binop_of(self.peek()) {
            if prec < min_prec {
                break;
            }
            self.advance();
            let rhs = self.binary(prec + 1)?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
            // A constant operation — literals and named integer constants — whose
            // exact value an `i64` step would wrap (`1<<64 - 1`, `big >> 65`
            // for `big = 1<<70`) is a constant expression: give it its exact
            // value now, as Go does, instead of wrapping at run time.
            if let Some(lit) = exact_const_literal(&lhs, &self.int_consts) {
                lhs = lit;
            }
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Tok::Minus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Neg,
                    rhs: Box::new(self.unary()?),
                })
            }
            Tok::Not => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Not,
                    rhs: Box::new(self.unary()?),
                })
            }
            // Unary `+` is a no-op on numbers.
            Tok::Plus => {
                self.advance();
                self.unary()
            }
            // `<-ch` — channel receive.
            Tok::Arrow => {
                self.advance();
                Ok(Expr::Recv {
                    chan: Box::new(self.unary()?),
                })
            }
            // `&x` — address-of (a no-copy reference on go-rs handles).
            Tok::Amp => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Addr,
                    rhs: Box::new(self.unary()?),
                })
            }
            // `^x` — bitwise complement.
            Tok::Caret => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::BitNot,
                    rhs: Box::new(self.unary()?),
                })
            }
            // `*p` — pointer dereference (identity on a go-rs handle).
            Tok::Star => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Deref,
                    rhs: Box::new(self.unary()?),
                })
            }
            _ => self.postfix(),
        }
    }

    fn postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.primary()?;
        loop {
            // Erase type arguments on a generic instantiation: `F[int](x)` and
            // `Stack[int]{…}`. When the base is a known generic name, the `[ … ]`
            // is type arguments (not an index), so consume and drop it, leaving
            // the bare name to be called or composite-literal'd below.
            if matches!(self.peek(), Tok::LBracket) {
                if let Expr::Ident(n) = &e {
                    if self.generic_names.contains(n) {
                        let base = n.clone();
                        // `F[int](x)`: keep the written type arguments for the
                        // call. Anything else erases them.
                        let save = self.pos;
                        let mut targs = Vec::new();
                        match self.type_args() {
                            Ok(targs) if matches!(self.peek(), Tok::LParen) => {
                                e = Expr::Instantiate { name: base, targs };
                                continue;
                            }
                            Ok(args) => targs = args,
                            Err(_) => {
                                self.pos = save;
                                self.skip_type_brackets()?;
                            }
                        }
                        // `Stack[int]{ … }` — a generic struct composite literal.
                        if matches!(self.peek(), Tok::LBrace) && self.struct_names.contains(&base) {
                            e = with_targs(self.struct_literal(base)?, targs);
                        } else if matches!(self.peek(), Tok::LBrace) {
                            // `Pair[int]{ … }` over a slice, array or map base —
                            // the base's literal under the defined name, as for a
                            // non-generic defined type in `primary`.
                            if let Some(ty) = self.defined_composite_base(&base) {
                                let line = self.line();
                                let lit = self.elided_literal(&ty)?;
                                e = Expr::Call {
                                    func: Box::new(Expr::Ident(base)),
                                    args: vec![lit],
                                    spread: false,
                                    line,
                                };
                            }
                        }
                        continue;
                    }
                }
                // A package-qualified base with a bracket group immediately
                // followed by `(` or `{` is a generic instantiation imported from
                // another package — `pkg.Func[T](…)` / `pkg.Type[T]{…}` — which the
                // local `generic_names` set can't know. Erase the type arguments.
                // Restricted to a `pkg.Name` selector base so an index-then-call
                // `fns[i](x)` (plain-ident base) is unaffected, and so is an
                // index of a field, `r.handlers["up"](x)`: `r` is no import.
                if matches!(&e, Expr::Selector { recv, .. }
                    if matches!(recv.as_ref(), Expr::Ident(p) if self.pkg_names.contains(p)))
                {
                    let next = self.bracket_group_next();
                    // `pkg.Func[T](…)` — a generic call. The `(` is never a loop
                    // body, so this is unambiguous.
                    if matches!(next, Some(Tok::LParen)) {
                        self.skip_type_brackets()?;
                        continue;
                    }
                    // `pkg.Type[T]{ … }` — a generic composite. Ambiguous with an
                    // index in a control header (`range m[k] {`), so gated.
                    if matches!(next, Some(Tok::LBrace)) && !self.no_composite {
                        self.skip_type_brackets()?;
                        if let Expr::Selector { recv, field } = &e {
                            if let Expr::Ident(pkg) = recv.as_ref() {
                                e = self.struct_literal(format!("{pkg}.{field}"))?;
                            }
                        }
                        continue;
                    }
                }
            }
            match self.peek() {
                Tok::Dot => {
                    self.advance();
                    // Type assertion `x.(T)` / type-switch guard `x.(type)`.
                    if self.eat(&Tok::LParen) {
                        let ty = if self.eat(&Tok::Type) {
                            "type".to_string()
                        } else {
                            self.type_name()?
                        };
                        self.expect(&Tok::RParen)?;
                        e = Expr::TypeAssert {
                            expr: Box::new(e),
                            ty,
                        };
                    } else {
                        let field = self.ident()?;
                        // `pkg.Type{ … }` — a composite literal of a type imported
                        // from another package. Recognized when the receiver is a
                        // bare package identifier and a `{` follows (outside a
                        // control-clause header). The linker qualifies `pkg.Type`
                        // to the merged struct name the compiler then resolves.
                        if !self.no_composite
                            && matches!(self.peek(), Tok::LBrace)
                            && matches!(&e, Expr::Ident(_))
                        {
                            let Expr::Ident(pkg) = &e else { unreachable!() };
                            e = self.named_literal(format!("{pkg}.{field}"))?;
                        } else {
                            e = Expr::Selector {
                                recv: Box::new(e),
                                field,
                            };
                        }
                    }
                }
                Tok::LBracket => {
                    self.advance();
                    // `recv[low:high]` slice expression, or `recv[index]`. Either
                    // bound of a slice may be omitted (`s[:hi]`, `s[lo:]`, `s[:]`).
                    let low = if matches!(self.peek(), Tok::Colon) {
                        None
                    } else {
                        Some(self.expr()?)
                    };
                    if self.eat(&Tok::Colon) {
                        let high = if matches!(self.peek(), Tok::RBracket | Tok::Colon) {
                            None
                        } else {
                            Some(self.expr()?)
                        };
                        // A three-index (full) slice `s[low:high:max]` — `max`
                        // caps the result's capacity at `max - low`.
                        let max = if self.eat(&Tok::Colon) {
                            Some(self.expr()?)
                        } else {
                            None
                        };
                        self.expect(&Tok::RBracket)?;
                        e = Expr::Slice {
                            recv: Box::new(e),
                            low: low.map(Box::new),
                            high: high.map(Box::new),
                            max: max.map(Box::new),
                        };
                    } else {
                        self.expect(&Tok::RBracket)?;
                        e = Expr::Index {
                            recv: Box::new(e),
                            index: Box::new(low.expect("index expr present")),
                        };
                    }
                }
                Tok::LParen => {
                    let line = self.line();
                    self.advance();
                    // Call-argument parentheses reset composite suppression.
                    let saved = self.no_composite;
                    self.no_composite = false;
                    let mut args = Vec::new();
                    let mut spread = false;
                    while !matches!(self.peek(), Tok::RParen) {
                        args.push(self.expr()?);
                        // `f(xs...)` — spread the last argument into a variadic call.
                        if matches!(self.peek(), Tok::Ellipsis) {
                            self.advance();
                            spread = true;
                        }
                        if !self.eat(&Tok::Comma) {
                            break;
                        }
                    }
                    self.expect(&Tok::RParen)?;
                    self.no_composite = saved;
                    e = Expr::Call {
                        func: Box::new(e),
                        args,
                        spread,
                        line,
                    };
                }
                _ => break,
            }
        }
        Ok(e)
    }

    fn primary(&mut self) -> Result<Expr, String> {
        let line = self.line();
        // `[]T{ … }` slice literal / `[]T(x)` conversion, or a fixed-size array
        // literal `[N]T{ … }` / `[...]T{ … }`.
        if matches!(self.peek(), Tok::LBracket) {
            // Peek past `[` to distinguish a slice (`[]`) from an array (`[N]`
            // or `[...]`).
            if matches!(self.peek2(), Tok::RBracket) {
                return self.slice_literal();
            }
            return self.array_literal();
        }
        // `struct{ … }{ … }` — an anonymous struct composite literal.
        if matches!(self.peek(), Tok::Struct) {
            let ty = self.anon_struct_type()?;
            return self.struct_literal(ty);
        }
        // `interface{ … }(x)` — a conversion to an inline interface type. The
        // type is named the way `type_name` registers it, so the call resolves
        // as the identity conversion `any(x)` / `Named(x)` already does; the
        // empty method set is the predeclared `any`.
        if matches!(self.peek(), Tok::Interface) {
            let ty = self.type_name()?;
            return Ok(Expr::Ident(if ty == "interface{}" {
                "any".to_string()
            } else {
                ty
            }));
        }
        match self.advance() {
            Tok::Int(n) => Ok(Expr::Int(n)),
            Tok::Rune(n) => Ok(Expr::Rune(n)),
            Tok::Float(f, dec) => Ok(Expr::Float(f, dec)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::True => Ok(Expr::Bool(true)),
            Tok::False => Ok(Expr::Bool(false)),
            Tok::Ident(s) => {
                match s.as_str() {
                    // `map[K]V{ … }` map composite literal.
                    "map" if matches!(self.peek(), Tok::LBracket) => self.map_literal(),
                    // `make([]T, n)` / `make(map[K]V)`.
                    "make" if matches!(self.peek(), Tok::LParen) => self.make_expr(),
                    // `new(T)` — a pointer to a zero value of T. Faithful lowering:
                    // `&T{}` for a struct (the compiler zero-fills missing fields),
                    // and address-of the scalar zero value otherwise.
                    "new" if matches!(self.peek(), Tok::LParen) => self.new_expr(),
                    // `T{ … }` struct composite literal (T declared as a struct).
                    // In a control header the `{` opens the body instead.
                    _ if !matches!(self.peek(), Tok::LBrace) || self.no_composite => {
                        Ok(Expr::Ident(s))
                    }
                    _ if self.struct_names.contains(&s) => self.struct_literal(s),
                    // `T{ … }` where `T` is a defined type over a slice, array
                    // or map: the literal is the base's, and the defined name is
                    // kept as the conversion `T(<base literal>)` — which is what
                    // the type already means, and needs no new node.
                    // `S{ … }` where `S` is a type parameter with a composite
                    // core type (`S ~[]E`): erased, it is a literal of the core.
                    _ if self.type_param_cores.contains_key(&s) => {
                        let core = self.type_param_cores[&s].clone();
                        self.elided_literal(&core)
                    }
                    // Any other name before a `{` outside a control header is
                    // still a literal's type, one this file does not declare.
                    _ => self.named_literal(s),
                }
            }
            Tok::LParen => {
                // `(*T)(x)` — a conversion to a pointer type, which leaves the
                // value as it is. Only when `T` names a type (a built-in, a
                // struct or a defined one): `(*f)(x)` calls through a pointer.
                // It is kept as the conversion call `*T(x)`, the way `[]T(x)`
                // is, because the pointer's type is what `%T`, dispatch and an
                // interface box read.
                if let Some(ty) = self.paren_type() {
                    self.advance(); // `(`
                    let inner = self.expr()?;
                    self.eat(&Tok::Comma);
                    self.expect(&Tok::RParen)?;
                    return Ok(Expr::Call {
                        func: Box::new(Expr::Ident(ty)),
                        args: vec![inner],
                        spread: false,
                        line,
                    });
                }
                if matches!(self.peek(), Tok::Star) {
                    let save = self.pos;
                    let line = self.line();
                    self.advance();
                    if let Ok(ty) = self.type_name() {
                        let is_type = self.struct_names.contains(&ty)
                            || self.defined.contains_key(&ty)
                            || self.scalar_defined.contains_key(&ty)
                            || INT_TYPE_NAMES.contains(&ty.as_str())
                            || matches!(
                                ty.as_str(),
                                "float32" | "float64" | "string" | "bool" | "error" | "any"
                            );
                        if is_type
                            && matches!(self.peek(), Tok::RParen)
                            && matches!(self.peek2(), Tok::LParen)
                        {
                            self.advance();
                            self.advance();
                            let inner = self.expr()?;
                            self.expect(&Tok::RParen)?;
                            return Ok(Expr::Call {
                                func: Box::new(Expr::Ident(format!("*{ty}"))),
                                args: vec![inner],
                                spread: false,
                                line,
                            });
                        }
                    }
                    self.pos = save;
                }
                // Parentheses reset the composite-literal suppression: `if
                // (Point{}).x > 0 { … }` is a valid composite inside a header.
                let saved = self.no_composite;
                self.no_composite = false;
                let e = self.expr()?;
                self.expect(&Tok::RParen)?;
                self.no_composite = saved;
                Ok(e)
            }
            // A function literal (closure): `func(params) results { body }`.
            Tok::Func => {
                self.expect(&Tok::LParen)?;
                let (params, variadic) = self.params()?;
                self.expect(&Tok::RParen)?;
                let (result_names, results): (Vec<String>, Vec<String>) =
                    self.results()?.into_iter().unzip();
                // The body is its own statement context, even inside a header.
                let saved = std::mem::replace(&mut self.no_composite, false);
                let body = self.block()?;
                self.no_composite = saved;
                if self.check_returns {
                    crate::returns::check(&results, &result_names, &body)
                        .map_err(|e| format!("go-rs: {e} in function literal (line {line})"))?;
                }
                Ok(Expr::FuncLit {
                    params,
                    results,
                    result_names,
                    body,
                    variadic,
                })
            }
            other => Err(format!(
                "go-rs: unexpected token `{other}` in expression on line {line}"
            )),
        }
    }

    /// The type of a conversion `(T)(x)` whose opening `(` is consumed, when
    /// what stands inside the parentheses can only be a type: a pointer to a
    /// composite, generic or imported type (`(*[4]byte)(b)`, `(*Node[K])(p)`),
    /// a slice, map, channel, function or interface type. Leaves the cursor on
    /// the operand's `(`; consumes nothing when it is not one.
    fn paren_type(&mut self) -> Option<String> {
        let mut at = 0;
        while matches!(self.peek_at(at), Tok::Star) {
            at += 1;
        }
        let only_a_type = match self.peek_at(at) {
            Tok::LBracket | Tok::Chan | Tok::Func | Tok::Interface | Tok::Struct => true,
            Tok::Arrow => matches!(self.peek_at(at + 1), Tok::Chan),
            Tok::Ident(n) if n == "map" => matches!(self.peek_at(at + 1), Tok::LBracket),
            Tok::Ident(n) if at > 0 => {
                self.generic_names.contains(n) && matches!(self.peek_at(at + 1), Tok::LBracket)
                    || self.pkg_names.contains(n)
                        && matches!(self.peek_at(at + 1), Tok::Dot)
                        && matches!(self.peek_at(at + 3), Tok::RParen)
            }
            _ => false,
        };
        if !only_a_type {
            return None;
        }
        let save = self.pos;
        match self.type_name() {
            Ok(ty) if matches!(self.peek(), Tok::RParen) && matches!(self.peek2(), Tok::LParen) => {
                self.advance();
                Some(ty)
            }
            _ => {
                self.pos = save;
                None
            }
        }
    }

    /// `[]T{ e0, e1, … }` (slice composite literal) or `[]T(x)` (a slice
    /// conversion — `[]byte(s)` / `[]rune(s)`).
    fn slice_literal(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LBracket)?;
        self.expect(&Tok::RBracket)?;
        let elem_ty = self.type_name()?;
        // `[]byte(x)` / `[]rune(x)` — a conversion, not a composite literal.
        if matches!(self.peek(), Tok::LParen) {
            let line = self.line();
            self.expect(&Tok::LParen)?;
            let arg = self.expr()?;
            self.expect(&Tok::RParen)?;
            return Ok(Expr::Call {
                func: Box::new(Expr::Ident(format!("[]{elem_ty}"))),
                args: vec![arg],
                spread: false,
                line,
            });
        }
        // Each element may elide the type: `[]T{ {…}, {…} }` means
        // `[]T{ T{…}, T{…} }`, for a struct `T` and for a container `T` alike.
        let elems = self.indexed_elems(&elem_ty, None)?;
        Ok(Expr::SliceLit {
            elem_ty,
            elems,
            array_len: None,
        })
    }

    /// `[N]T{ … }` / `[...]T{ … }` fixed-size array literal — a `SliceLit`
    /// carrying the array's length, which is what makes its static type the
    /// value type `[N]T` rather than the reference type `[]T`.
    /// Elements may be sequential (`v0, v1, …`) or index-keyed (`3: v`), the
    /// latter zero-filling any gaps; a `[...]` array is sized by its elements.
    fn array_literal(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LBracket)?;
        // Size: `...` (element-sized) or a constant expression `[N]`.
        let fixed_len: Option<usize> = if matches!(self.peek(), Tok::Ellipsis) {
            self.advance();
            None
        } else {
            let n = self.expr()?;
            self.const_int(&n).map(|n| n as usize)
        };
        self.expect(&Tok::RBracket)?;
        let elem_ty = self.type_name()?;
        // `[N]T(x)` — a slice-to-array conversion (Go 1.20), not a literal.
        if let (Some(n), true) = (fixed_len, matches!(self.peek(), Tok::LParen)) {
            let line = self.line();
            self.advance();
            let arg = self.expr()?;
            self.expect(&Tok::RParen)?;
            return Ok(Expr::Call {
                func: Box::new(Expr::Ident(format!("[{n}]{elem_ty}"))),
                args: vec![arg],
                spread: false,
                line,
            });
        }
        let elems = self.indexed_elems(&elem_ty, fixed_len)?;
        let len = elems.len();
        Ok(Expr::SliceLit {
            elem_ty,
            elems,
            array_len: Some(len),
        })
    }

    /// `map[K]V{ k0: v0, … }` (already consumed the `map` ident).
    fn map_literal(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LBracket)?;
        let key_ty = self.type_name()?;
        self.expect(&Tok::RBracket)?;
        let val_ty = self.type_name()?;
        // `map[K]V(x)` — a conversion, not a literal.
        if matches!(self.peek(), Tok::LParen) {
            let line = self.line();
            self.advance();
            let arg = self.expr()?;
            self.expect(&Tok::RParen)?;
            return Ok(Expr::Call {
                func: Box::new(Expr::Ident(format!("map[{key_ty}]{val_ty}"))),
                args: vec![arg],
                spread: false,
                line,
            });
        }
        self.expect(&Tok::LBrace)?;
        let mut pairs = Vec::new();
        while !matches!(self.peek(), Tok::RBrace) {
            let k = self.elem_or_expr(&key_ty)?;
            self.expect(&Tok::Colon)?;
            let v = self.elem_or_expr(&val_ty)?;
            pairs.push((k, v));
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(&Tok::RBrace)?;
        Ok(Expr::MapLit {
            key_ty,
            val_ty,
            pairs,
        })
    }

    /// One element of a composite literal whose element type is `ty`. A bare
    /// `{ … }` here is Go's elided element type — `[][]int{{1, 2}}` means
    /// `[][]int{[]int{1, 2}}` — so it is parsed as a literal of `ty` rather than
    /// as an expression. Anything else is an ordinary expression.
    fn elem_or_expr(&mut self, ty: &str) -> Result<Expr, String> {
        if !matches!(self.peek(), Tok::LBrace) {
            return self.expr();
        }
        self.elided_literal(ty)
    }

    /// The base of a defined type whose base is a composite — a slice, an array
    /// or a map — so `Name{…}` can be parsed as that base's literal. `None` for
    /// an undeclared name or one whose base takes no composite literal (`int`,
    /// `func(…)`, `chan T`, a pointer).
    ///
    /// An imported `pkg.Name` is looked up in the package's own declarations.
    fn defined_composite_base(&self, name: &str) -> Option<String> {
        let base = match name.split_once('.') {
            Some((alias, ty)) => {
                let (_, path, _) = self.imported.iter().find(|(n, _, _)| n == alias)?;
                crate::pkg::defined_base(path, alias, ty)?
            }
            // `type A B` over a composite `B` is one too.
            None => {
                let mut base = self.defined.get(name)?;
                while let Some(next) = self.defined.get(base).filter(|n| *n != base) {
                    base = next;
                }
                base.clone()
            }
        };
        let composite = base.starts_with("[]")
            || base.starts_with("map[")
            || (array_elem_ty(&base).is_some() && array_len_of(&base).is_some());
        composite.then_some(base)
    }

    /// A `{ … }` standing in for a literal of the known element type `ty`.
    /// Reconstructs which literal form `ty` calls for, since the type text was
    /// written once on the outer literal and elided on every element.
    fn elided_literal(&mut self, ty: &str) -> Result<Expr, String> {
        // `[][2]int{{1, 2}}` elides an *array* element, which keeps its length
        // (and so its value semantics); a gap left by a short `{…}` is the
        // element type's own zero, exactly as in the written `[N]T{…}` form.
        if let (Some(inner), Some(n)) = (array_elem_ty(ty), array_len_of(ty)) {
            let elems = self.indexed_elems(inner, Some(n))?;
            return Ok(Expr::SliceLit {
                elem_ty: inner.to_string(),
                elems,
                array_len: Some(n),
            });
        }
        if let Some(inner) = ty.strip_prefix("[]") {
            let elems = self.indexed_elems(inner, None)?;
            return Ok(Expr::SliceLit {
                elem_ty: inner.to_string(),
                elems,
                array_len: None,
            });
        }
        if let Some((key_ty, val_ty)) = split_map_type(ty) {
            self.expect(&Tok::LBrace)?;
            let mut pairs = Vec::new();
            while !matches!(self.peek(), Tok::RBrace) {
                let k = self.elem_or_expr(&key_ty)?;
                self.expect(&Tok::Colon)?;
                let v = self.elem_or_expr(&val_ty)?;
                pairs.push((k, v));
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
            self.expect(&Tok::RBrace)?;
            return Ok(Expr::MapLit {
                key_ty,
                val_ty,
                pairs,
            });
        }
        // Anything else names a type: a struct — declared, or an inline
        // `struct{…}` — or a defined slice, array or map.
        self.named_literal(ty.to_string())
    }

    /// `Name{ … }` of a declared or imported type, the name already consumed:
    /// a struct's literal, or — for a type defined over a slice, array or map
    /// (`url.Values{"k": {"v"}}`) — the base's literal converted to `Name`.
    fn named_literal(&mut self, name: String) -> Result<Expr, String> {
        let Some(base) = self.defined_composite_base(&name) else {
            return self.struct_literal(name);
        };
        let line = self.line();
        let lit = self.elided_literal(&base)?;
        Ok(Expr::Call {
            func: Box::new(Expr::Ident(name)),
            args: vec![lit],
            spread: false,
            line,
        })
    }

    /// The `{ … }` element list of a slice or array literal of element type
    /// `elem_ty`, laid out by index. An element is sequential (`v`) or keyed by
    /// a constant index (`3: v`, `Invalid: "invalid"` as `internal/abi` writes
    /// its kind-name table); a sequential element takes the index after the
    /// previous one, and a gap is the element type's zero. The length is
    /// `fixed_len` for a `[N]T`, else one past the highest index.
    ///
    /// Elements are laid out, not evaluated, here: a keyed list whose indices
    /// run backwards evaluates its elements in index order rather than source
    /// order, which only a side-effecting element can observe.
    fn indexed_elems(
        &mut self,
        elem_ty: &str,
        fixed_len: Option<usize>,
    ) -> Result<Vec<Expr>, String> {
        let mut placed: Vec<(usize, Expr)> = Vec::new();
        let mut next = 0usize;
        let mut keyed = false;
        self.brace_list(|p| {
            // A bare `{ … }` is an elided composite of the element type and
            // cannot be an index key, so it is always sequential.
            let (idx, v) = if matches!(p.peek(), Tok::LBrace) {
                (next, p.elided_literal(elem_ty)?)
            } else {
                let first = p.expr()?;
                if p.eat(&Tok::Colon) {
                    let idx = p.const_int(&first).filter(|i| *i >= 0).ok_or_else(|| {
                        format!(
                            "go-rs: index in a composite literal must be a non-negative constant (line {})",
                            p.line()
                        )
                    })? as usize;
                    keyed = true;
                    (idx, p.elem_or_expr(elem_ty)?)
                } else {
                    (next, first)
                }
            };
            placed.push((idx, v));
            next = idx + 1;
            Ok(())
        })?;
        let len = fixed_len.unwrap_or_else(|| placed.iter().map(|(i, _)| i + 1).max().unwrap_or(0));
        if !keyed && placed.len() == len {
            return Ok(placed.into_iter().map(|(_, v)| v).collect());
        }
        let mut elems: Vec<Expr> = (0..len).map(|_| self.zero_value_expr(elem_ty)).collect();
        for (idx, v) in placed {
            if idx < len {
                elems[idx] = v;
            }
        }
        Ok(elems)
    }

    /// `{ a, b, … }` — a comma-separated brace list, each element parsed by `f`.
    fn brace_list<T>(
        &mut self,
        mut f: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        self.expect(&Tok::LBrace)?;
        let saved = self.no_composite;
        self.no_composite = false;
        let mut out = Vec::new();
        while !matches!(self.peek(), Tok::RBrace) {
            out.push(f(self)?);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.no_composite = saved;
        self.expect(&Tok::RBrace)?;
        Ok(out)
    }

    /// `T{ … }` — positional `T{a, b}` or keyed `T{x: a, y: b}`.
    fn struct_literal(&mut self, type_name: String) -> Result<Expr, String> {
        self.expect(&Tok::LBrace)?;
        // Inside the composite's braces the `{`-ambiguity is over, so nested
        // composites in field values are allowed again.
        let saved = self.no_composite;
        self.no_composite = false;
        let mut fields = Vec::new();
        while !matches!(self.peek(), Tok::RBrace) {
            // Keyed element: `ident :` (but not `::`); otherwise positional.
            let key = if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek2(), Tok::Colon)
            {
                let n = self.ident()?;
                self.expect(&Tok::Colon)?;
                Some(n)
            } else {
                None
            };
            let val = self.expr()?;
            fields.push((key, val));
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(&Tok::RBrace)?;
        self.no_composite = saved;
        Ok(Expr::StructLit { type_name, fields })
    }

    /// `new(T)` — allocate a zero value of `T` and return a pointer to it. A
    /// struct `T` lowers to `&T{}` (the compiler zero-fills missing fields); a
    /// scalar `T` lowers to the address of its zero value.
    fn new_expr(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let start = self.pos;
        let ty = match self.type_name() {
            Ok(ty) if matches!(self.peek(), Tok::RParen) && self.may_name_type(&ty) => ty,
            // `new(expr)` (Go 1.26) — a pointer to a variable holding `expr`.
            _ => {
                self.pos = start;
                let saved = std::mem::replace(&mut self.no_composite, false);
                let init = self.expr()?;
                self.no_composite = saved;
                self.expect(&Tok::RParen)?;
                return Ok(Expr::Call {
                    func: Box::new(Expr::Ident("$new".to_string())),
                    args: vec![init],
                    spread: false,
                    line: self.line(),
                });
            }
        };
        self.expect(&Tok::RParen)?;
        // A qualified `pkg.T` is a type this file cannot see; the compiler,
        // which has every linked package's types, zeroes it as a struct or as
        // whatever else it turns out to be.
        let imported = ty.contains('.') && ty.starts_with(|c: char| c.is_alphabetic() || c == '_');
        let inner = if let Some(zero) = self.instantiated_zero(start, &ty) {
            zero
        } else if imported || self.struct_names.contains(&ty) {
            Expr::StructLit {
                type_name: ty,
                fields: Vec::new(),
            }
        } else if let Some(basic) = self.scalar_defined.get(&ty) {
            // `new(Celsius)` is `&` of the zero converted to `Celsius`, so the
            // pointer is typed `*Celsius` rather than `*int`.
            Expr::Call {
                func: Box::new(Expr::Ident(ty.clone())),
                args: vec![zero_expr(basic)],
                spread: false,
                line: 0,
            }
        } else if matches!(
            ty.as_str(),
            "float32" | "float64" | "string" | "bool" | "int" | "int64"
        ) {
            zero_expr(&ty)
        } else {
            // Any other type needs the variable `new` declares spelled out:
            // `func() *T { var x T; return &x }()`.
            let var = "$new".to_string();
            let line = self.line();
            return Ok(Expr::Call {
                func: Box::new(Expr::FuncLit {
                    params: Vec::new(),
                    results: vec![format!("*{ty}")],
                    result_names: Vec::new(),
                    body: vec![
                        Stmt::Var {
                            name: var.clone(),
                            ty: Some(ty),
                            init: None,
                            line,
                        },
                        Stmt::Return(
                            vec![Expr::Unary {
                                op: crate::ast::UnOp::Addr,
                                rhs: Box::new(Expr::Ident(var)),
                            }],
                            line,
                        ),
                    ],
                    variadic: false,
                }),
                args: Vec::new(),
                spread: false,
                line,
            });
        };
        Ok(Expr::Unary {
            op: crate::ast::UnOp::Addr,
            rhs: Box::new(inner),
        })
    }

    /// Whether the type text `ty` can be a type: any composite spelling, a
    /// predeclared, declared, qualified or type-parameter name. A plain name
    /// that is none of them is a variable or constant (`new(x)`).
    fn may_name_type(&self, ty: &str) -> bool {
        !ty.chars().all(|c| c.is_alphanumeric() || c == '_')
            || INT_TYPE_NAMES.contains(&ty)
            || matches!(
                ty,
                "float32"
                    | "float64"
                    | "complex64"
                    | "complex128"
                    | "string"
                    | "bool"
                    | "error"
                    | "any"
            )
            || self.struct_names.contains(ty)
            || self.iface_names.contains(ty)
            || self.defined.contains_key(ty)
            || self.type_params.iter().any(|t| t == ty)
    }

    /// `make([]T, len[, cap])` (slice) or `make(map[K]V)` (map). The first
    /// argument is a type; a slice may carry a length and a capacity.
    fn make_expr(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let ty = self.type_name()?;
        // `make(chan T, cap)` — a channel, written or through a defined
        // channel type (`type queue chan string; make(queue, 5)`).
        let chan_ty = match self.defined.get(&ty) {
            Some(base) if base.starts_with("chan ") => base.clone(),
            _ => ty.clone(),
        };
        if let Some(elem) = chan_ty.strip_prefix("chan ") {
            let elem_ty = elem.trim().to_string();
            let cap = if self.eat(&Tok::Comma) {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            self.expect(&Tok::RParen)?;
            return Ok(Expr::MakeChan { cap, elem_ty });
        }
        // `make(T, …)` for a defined slice or map type makes its base and
        // converts it to `T`, the way `T{…}` is parsed — so the result has
        // `T`'s methods rather than being made as a slice whatever `T` is.
        let line = self.line();
        let written = ty.clone();
        let mut ty = ty;
        while let Some(base) = self.defined.get(&ty).filter(|b| **b != ty) {
            ty = base.clone();
        }
        let is_map = ty.starts_with("map[");
        let mut len = None;
        let mut cap = None;
        if self.eat(&Tok::Comma) {
            len = Some(Box::new(self.expr()?));
            if self.eat(&Tok::Comma) {
                cap = Some(Box::new(self.expr()?));
            }
        }
        self.expect(&Tok::RParen)?;
        // A slice records its element type (which fills `elem_zero`); a map has
        // no element zero to build, so it records the whole written `map[K]V` —
        // the only place that type survives, and what lets a `m[k]` element be
        // typed at a use site.
        let elem_ty = ty.strip_prefix("[]").unwrap_or("");
        let make = Expr::Make {
            is_map,
            len,
            cap,
            elem_ty: if is_map {
                ty.clone()
            } else {
                elem_ty.to_string()
            },
            // Every element gets its own zero, built by the one rule in
            // `zero_value_expr` — without it `make([]T, n)` fills with integers
            // and the first `s[i].f = v` panics on a nil dereference.
            elem_zero: Box::new(self.zero_value_expr(elem_ty)),
        };
        if written == ty {
            return Ok(make);
        }
        Ok(Expr::Call {
            func: Box::new(Expr::Ident(written)),
            args: vec![make],
            spread: false,
            line,
        })
    }
}

/// Order package-level declarations for initialization, per the Go spec's
/// "Package initialization": repeatedly take the earliest declaration, in
/// source order, whose initializer depends on no variable still uninitialized.
/// A declaration depends on the package-level names its initializer mentions,
/// and — transitively — on those mentioned by the bodies of the package
/// functions it (or they) reference. So `var a = b + 1; var b = f(); func f()
/// int { return c }; var c = 2` initializes `c`, `b`, `a`.
///
/// Grouped `var (…)` / `const (…)` blocks are flattened, because the rule is
/// per variable, not per group. A dependency cycle cannot occur in a program
/// Go accepts; if one is left, the rest keep their source order.
fn init_order(decls: Vec<Stmt>, funcs: &[Func]) -> Vec<Stmt> {
    fn flatten(s: Stmt, out: &mut Vec<Stmt>) {
        match s {
            Stmt::Block(ss) => ss.into_iter().for_each(|s| flatten(s, out)),
            s => out.push(s),
        }
    }
    fn declared(s: &Stmt) -> Vec<String> {
        match s {
            Stmt::Var { name, .. } => vec![name.clone()],
            Stmt::Short { names, .. } => names.clone(),
            _ => Vec::new(),
        }
    }
    fn mentions(s: &Stmt) -> HashSet<String> {
        let mut out = HashSet::new();
        match s {
            // The declared name itself is not a dependency of its initializer.
            Stmt::Var { init: Some(e), .. } => crate::compiler::free_stmt(
                &Stmt::ExprStmt(e.clone()),
                &mut HashSet::new(),
                &mut out,
            ),
            Stmt::Var { init: None, .. } => {}
            s => crate::compiler::free_stmt(s, &mut HashSet::new(), &mut out),
        }
        out
    }
    let mut units = Vec::new();
    decls.into_iter().for_each(|s| flatten(s, &mut units));

    let funcs: HashMap<&str, &Func> = funcs
        .iter()
        .filter(|f| f.receiver.is_none())
        .map(|f| (f.name.as_str(), f))
        .collect();
    let owner: HashMap<String, usize> = units
        .iter()
        .enumerate()
        .flat_map(|(i, s)| declared(s).into_iter().map(move |n| (n, i)))
        .collect();
    // Each unit's dependencies: the other units owning a name it reaches.
    let deps: Vec<HashSet<usize>> = units
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut seen_funcs = HashSet::new();
            let mut pending: Vec<String> = mentions(s).into_iter().collect();
            let mut out = HashSet::new();
            while let Some(name) = pending.pop() {
                if let Some(&j) = owner.get(&name) {
                    if j != i {
                        out.insert(j);
                    }
                } else if let Some(f) = funcs.get(name.as_str()) {
                    if seen_funcs.insert(name) {
                        let mut bound: HashSet<String> =
                            f.params.iter().map(|p| p.name.clone()).collect();
                        bound.extend(f.result_names.iter().cloned());
                        let mut free = HashSet::new();
                        f.body
                            .iter()
                            .for_each(|s| crate::compiler::free_stmt(s, &mut bound, &mut free));
                        pending.extend(free);
                    }
                }
            }
            out
        })
        .collect();

    let mut done = vec![false; units.len()];
    let mut order = Vec::with_capacity(units.len());
    while order.len() < units.len() {
        let ready = (0..units.len())
            .find(|&i| !done[i] && deps[i].iter().all(|&j| done[j]))
            .or_else(|| (0..units.len()).find(|&i| !done[i]))
            .expect("an undone unit remains");
        done[ready] = true;
        order.push(ready);
    }
    let mut slots: Vec<Option<Stmt>> = units.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| slots[i].take().expect("each unit is placed once"))
        .collect()
}

/// The predeclared integer types — a conversion to one keeps a constant integer.
const INT_TYPE_NAMES: &[&str] = &[
    "int", "int8", "int16", "int32", "int64", "uint", "uint8", "uint16", "uint32", "uint64",
    "uintptr", "byte", "rune",
];

/// The constant integer value of an expression, if it folds to one — used for
/// array sizes and index-keyed array-literal elements. Handles literals, named
/// integer constants from `consts`, a conversion to an integer type
/// (`int(N)`), and the unary/binary arithmetic that appears in array bounds.
fn const_int_of(e: &Expr, consts: &HashMap<String, i128>) -> Option<i64> {
    i64::try_from(const_int_wide(e, consts)?).ok()
}

/// [`const_int_of`] before its result is narrowed to `i64`. Go constants are
/// exact, so an intermediate may leave `i64` and come back (`1 << 70 >> 68` is
/// `4`); folding in `i128` keeps every such expression whose steps fit there,
/// and one that overflows even that is not folded rather than wrapped.
fn const_int_wide(e: &Expr, consts: &HashMap<String, i128>) -> Option<i128> {
    const_int_exact(e, consts, &mut false)
}

/// The bit width of an unsigned integer type name, or `None` for any other.
fn unsigned_width(t: &str) -> Option<u32> {
    match t {
        "uint8" | "byte" => Some(8),
        "uint16" => Some(16),
        "uint32" => Some(32),
        "uint" | "uint64" | "uintptr" => Some(64),
        _ => None,
    }
}

/// The exported integer constants a vendored package declares at top level
/// (`unicode/utf8` → `UTFMax`, `RuneSelf`, …), empty for a package that is not
/// vendored. Each package is lexed and scanned once per process.
fn vendored_int_consts(path: &str) -> HashMap<String, i128> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, HashMap<String, i128>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(found) = cache.lock().expect("const cache").get(path) {
        return found.clone();
    }
    let consts: HashMap<String, i128> = crate::stdlib_vendor::source(path)
        .and_then(|src| lex(&src).ok())
        .map(|tokens| {
            let mut p = Parser::new(tokens);
            p.seed_imported_consts();
            p.scan_int_consts();
            p.int_consts
                .into_iter()
                .filter(|(n, _)| {
                    !n.contains('.') && n.starts_with(|c: char| c.is_ascii_uppercase())
                })
                .collect()
        })
        .unwrap_or_default();
    cache
        .lock()
        .expect("const cache")
        .insert(path.to_string(), consts.clone());
    consts
}

/// [`const_int_wide`], also reporting through `left_i64` whether any step's
/// value — an operand, an intermediate or the result — lies outside `i64`.
/// That is exactly when evaluating the expression at run time in `i64`
/// arithmetic would wrap where Go's exact constant arithmetic does not.
fn const_int_exact(e: &Expr, consts: &HashMap<String, i128>, left_i64: &mut bool) -> Option<i128> {
    let v = match e {
        Expr::Int(n) | Expr::Rune(n) => Some(i128::from(*n)),
        Expr::Ident(name) => consts.get(name).copied(),
        // An imported package's constant (`utf8.UTFMax`), keyed by the name
        // the import binds — see [`Parser::seed_imported_consts`].
        Expr::Selector { recv, field } => match recv.as_ref() {
            Expr::Ident(pkg) => consts.get(&format!("{pkg}.{field}")).copied(),
            _ => None,
        },
        Expr::Call {
            func,
            args,
            spread: false,
            ..
        } if args.len() == 1 => match func.as_ref() {
            // `len` of a string constant is a constant.
            Expr::Ident(f) if f == "len" => match &args[0] {
                Expr::Str(s) => Some(s.len() as i128),
                _ => None,
            },

            // `uint64(<negative literal>)` is how [`exact_const_literal`]
            // writes a constant above `i64`: the literal is its bit pattern.
            Expr::Ident(t)
                if unsigned_width(t) == Some(64) && matches!(args[0], Expr::Int(n) if n < 0) =>
            {
                let Expr::Int(n) = args[0] else {
                    unreachable!("matched above")
                };
                Some(i128::from(n as u64))
            }
            Expr::Ident(t) if INT_TYPE_NAMES.contains(&t.as_str()) => {
                let v = const_int_exact(&args[0], consts, left_i64)?;
                // A constant converted to an unsigned type must be in its
                // range; Go rejects `uint64(-1)`.
                match unsigned_width(t) {
                    Some(w) if v < 0 || v >> w != 0 => None,
                    _ => Some(v),
                }
            }
            _ => None,
        },
        Expr::Unary {
            op: crate::ast::UnOp::Neg,
            rhs,
        } => const_int_exact(rhs, consts, left_i64)?.checked_neg(),
        // `^x` is `-x - 1` on an untyped or signed constant, and flips only the
        // type's own bits on an unsigned one: `^uint64(0)` is `1<<64 - 1`.
        Expr::Unary {
            op: crate::ast::UnOp::BitNot,
            rhs,
        } => {
            let v = const_int_exact(rhs, consts, left_i64)?;
            let width = match rhs.as_ref() {
                Expr::Call { func, .. } => match func.as_ref() {
                    Expr::Ident(t) => unsigned_width(t),
                    _ => None,
                },
                _ => None,
            };
            Some(match width {
                Some(w) => v ^ ((1i128 << w) - 1),
                None => !v,
            })
        }
        Expr::Binary { op, lhs, rhs } => {
            use crate::ast::BinOp;
            let a = const_int_exact(lhs, consts, left_i64)?;
            let b = const_int_exact(rhs, consts, left_i64)?;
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
                // Shifting every bit out leaves the sign, as it does for an
                // exact constant.
                BinOp::Shr => u32::try_from(b).ok().map(|s| a >> s.min(i128::BITS - 1)),
                BinOp::BitAnd => Some(a & b),
                BinOp::BitOr => Some(a | b),
                BinOp::BitXor => Some(a ^ b),
                BinOp::AndNot => Some(a & !b),
                _ => None,
            }
        }
        _ => None,
    }?;
    if i64::try_from(v).is_err() {
        *left_i64 = true;
    }
    Some(v)
}

/// The value a constant initializer has to be given as a literal, or `None`
/// when evaluating it at run time is already exact.
///
/// A constant is lowered as a variable whose initializer runs in the VM's `i64`
/// arithmetic, which wraps. That matches Go's exact constant arithmetic as long
/// as every step stays in `i64`; when one does not — `1<<64 - 1`, `big >> 1`
/// on `big = 1<<64 - 1` — the expression is folded instead. A result in the
/// `uint64` range above `i64` is written `uint64(<bit pattern>)`: the bit
/// pattern is how a `uint64` value is held, and the conversion around it both
/// types it unsigned and lets [`const_int_exact`] read the exact value back
/// (a negative operand is otherwise no `uint64` constant at all).
fn exact_const_literal(e: &Expr, consts: &HashMap<String, i128>) -> Option<Expr> {
    let mut left_i64 = false;
    let v = const_int_exact(e, consts, &mut left_i64)?;
    if !left_i64 {
        return None;
    }
    if let Ok(n) = i64::try_from(v) {
        return Some(Expr::Int(n));
    }
    let bits = u64::try_from(v).ok()? as i64;
    Some(Expr::Call {
        func: Box::new(Expr::Ident("uint64".to_string())),
        args: vec![Expr::Int(bits)],
        spread: false,
        line: 0,
    })
}

/// Record the type arguments a generic struct literal was written with, as a
/// [`crate::ast::TARGS_FIELD`] entry the compiler takes out of the fields.
fn with_targs(lit: Expr, targs: Vec<String>) -> Expr {
    match lit {
        Expr::StructLit {
            type_name,
            mut fields,
        } if !targs.is_empty() => {
            let inst = Expr::Instantiate {
                name: type_name.clone(),
                targs,
            };
            fields.push((Some(crate::ast::TARGS_FIELD.to_string()), inst));
            Expr::StructLit { type_name, fields }
        }
        lit => lit,
    }
}

/// The zero-value expression for a Go element type (drives `make([]T, n)` fill).
fn zero_expr(ty: &str) -> Expr {
    match ty {
        "float32" | "float64" => Expr::Float(0.0, Some((0, 0))),
        "string" => Expr::Str(String::new()),
        "bool" => Expr::Bool(false),
        _ => Expr::Int(0),
    }
}

/// The binary operator and its precedence for a token, or `None` if the token
/// is not a binary operator. Higher binds tighter (Go's five levels).
/// Replace every `iota` identifier in a constant expression with its integer
/// value `idx` (the const spec's index within its block).
fn subst_iota(e: Expr, idx: i64) -> Expr {
    let b = |e: Box<Expr>| Box::new(subst_iota(*e, idx));
    match e {
        Expr::Ident(n) if n == "iota" => Expr::Int(idx),
        Expr::Unary { op, rhs } => Expr::Unary { op, rhs: b(rhs) },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op,
            lhs: b(lhs),
            rhs: b(rhs),
        },
        Expr::Call {
            func,
            args,
            spread,
            line,
        } => Expr::Call {
            func: b(func),
            args: args.into_iter().map(|a| subst_iota(a, idx)).collect(),
            spread,
            line,
        },
        Expr::Index { recv, index } => Expr::Index {
            recv: b(recv),
            index: b(index),
        },
        Expr::Selector { recv, field } => Expr::Selector {
            recv: b(recv),
            field,
        },
        other => other,
    }
}

/// If `s` is a type-switch guard (`x.(type)` or `v := x.(type)`), return the
/// optional bound name and the asserted expression.
fn type_switch_guard(s: &Stmt) -> Option<(Option<String>, Expr)> {
    let is_type_assert = |e: &Expr| matches!(e, Expr::TypeAssert { ty, .. } if ty == "type");
    match s {
        Stmt::ExprStmt(e) if is_type_assert(e) => {
            if let Expr::TypeAssert { expr, .. } = e {
                Some((None, (**expr).clone()))
            } else {
                None
            }
        }
        Stmt::Short { names, values, .. } if names.len() == 1 && values.len() == 1 => {
            if let Expr::TypeAssert { expr, ty } = &values[0] {
                if ty == "type" {
                    return Some((Some(names[0].clone()), (**expr).clone()));
                }
            }
            None
        }
        _ => None,
    }
}

fn binop_of(t: &Tok) -> Option<(BinOp, u8)> {
    Some(match t {
        Tok::OrOr => (BinOp::Or, 1),
        Tok::AndAnd => (BinOp::And, 2),
        Tok::EqEq => (BinOp::Eq, 3),
        Tok::NotEq => (BinOp::Ne, 3),
        Tok::Lt => (BinOp::Lt, 3),
        Tok::Gt => (BinOp::Gt, 3),
        Tok::Le => (BinOp::Le, 3),
        Tok::Ge => (BinOp::Ge, 3),
        // Additive level (4): `+ - | ^`.
        Tok::Plus => (BinOp::Add, 4),
        Tok::Minus => (BinOp::Sub, 4),
        Tok::Pipe => (BinOp::BitOr, 4),
        Tok::Caret => (BinOp::BitXor, 4),
        // Multiplicative level (5): `* / % << >> & &^`.
        Tok::Star => (BinOp::Mul, 5),
        Tok::Slash => (BinOp::Div, 5),
        Tok::Percent => (BinOp::Mod, 5),
        Tok::Shl => (BinOp::Shl, 5),
        Tok::Shr => (BinOp::Shr, 5),
        Tok::Amp => (BinOp::BitAnd, 5),
        Tok::AndNot => (BinOp::AndNot, 5),
        _ => return None,
    })
}

/// Extract the expression from a statement that is required to be an expression
/// (a `for`/`if` condition parsed as a simple statement).
fn stmt_into_expr(s: Stmt, line: u32) -> Result<Expr, String> {
    match s {
        Stmt::ExprStmt(e) => Ok(e),
        _ => Err(format!(
            "go-rs: expected a boolean expression on line {line}"
        )),
    }
}

/// Split `map[K]V` into `(K, V)`, matching brackets so a map-keyed-by-map or a
/// slice value (`map[string][]int`) splits at the right `]`. Returns `None` for
/// any type that isn't a map.
fn split_map_type(ty: &str) -> Option<(String, String)> {
    let rest = ty.strip_prefix("map[")?;
    let mut depth = 1usize;
    for (i, c) in rest.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((rest[..i].to_string(), rest[i + 1..].to_string()));
                }
            }
            _ => {}
        }
    }
    None
}

/// The names a `const` statement declares without a type, with its line, into
/// [`Program::untyped_consts`].
fn collect_untyped_consts(s: &Stmt, out: &mut Vec<(String, u32)>) {
    match s {
        Stmt::Var {
            name,
            ty: None,
            line,
            ..
        } => out.push((name.clone(), *line)),
        Stmt::Block(ss) => ss.iter().for_each(|s| collect_untyped_consts(s, out)),
        _ => {}
    }
}
