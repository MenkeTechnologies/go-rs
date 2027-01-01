//! Multi-package linking: resolve `import` paths to Go **source**, parse each
//! imported package, and merge everything into one compile unit.
//!
//! go-rs is an executor swap — the standard library is real Go code, so an
//! imported package is *run from its source*, not reimplemented. Each package's
//! top-level names are qualified with the import path (`errors.New`,
//! `errors.errorString`) so many packages coexist in one [`crate::ast::Program`] that
//! the existing single-program [`crate::compiler`] then lowers unchanged.
//!
//! A small set of packages ([`NATIVE`]) stay as host builtins: the irreducible
//! runtime/I-O boundary (`fmt` writes to stdout, `os` touches the OS) that can't
//! be expressed in portable Go. Everything else is loaded from source.

use crate::ast::*;
use crate::compiler::{free_stmt, walk_stmt_exprs};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Packages provided by native host builtins (the runtime/syscall boundary) —
/// left as package selectors for the compiler, never loaded from source.
pub const NATIVE: &[&str] = &["fmt", "strings", "strconv", "math", "sort", "os"];

/// Names a vendored package references but does not declare: host intrinsics the
/// compiler lowers directly (`errors.asTag` needs the runtime type tag a type
/// switch dispatches on, which no Go source can name). Listed here so they are
/// qualified like the package's own names — a user program's `runtimeTypeTag`
/// then cannot capture the reference.
const INTRINSICS: &[(&str, &str)] = &[
    ("errors", "runtimeTypeTag"),
    ("os", "writeFd"),
    ("os", "readFd"),
    ("os", "openFd"),
    ("os", "closeFd"),
    ("os", "fdSize"),
    ("os", "unlinkPath"),
    ("os", "rmdirPath"),
    ("os", "statPath"),
    ("os", "statFd"),
    ("os", "seekFd"),
    ("os", "dirEntries"),
    ("os", "mkdirPath"),
    ("os", "renamePath"),
    ("os", "symlinkPath"),
    ("os", "chmodPath"),
    ("os", "chdirPath"),
    ("os", "linkTarget"),
    ("os", "workDir"),
    ("os", "envValue"),
    ("os", "envSet"),
    ("os", "runtimeRand"),
    ("math/rand", "runtimeRand"),
    ("math/rand/v2", "runtimeRand"),
    ("fmt", "typeString"),
    ("fmt", "ptrElemKind"),
    ("fmt", "setPtrElem"),
    ("syscall", "strerror"),
    ("syscall", "sysConst"),
    ("slices", "sliceOverlap"),
    ("time", "nowNano"),
    ("time", "monoNano"),
    ("time", "sleepHint"),
    ("time", "yield"),
];

/// Whether a type name is the parser's canonical name for an anonymous interface
/// (`interface{Unwrap}`), which names a method set rather than a package's type.
fn is_anon_iface(name: &str) -> bool {
    name.starts_with("interface{")
}

/// Resolve, parse, qualify, and merge every (source) package imported by `main`
/// (transitively) into it, returning a single program the compiler can lower.
pub fn link(mut main: Program) -> Result<Program, String> {
    let mut loaded: HashMap<String, Program> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    // `os`'s Go half (`goroot/os_file.go`) reports `io.EOF`, `*fs.PathError`
    // and `syscall.Errno`, so a program that imports `os` links those packages
    // even when it never names them. They are loaded first, so their
    // initializers are the leading ones and `os`'s own can follow them
    // directly — ahead of any other package's, which may read `os.Stdout`.
    // `fmt`'s scanners (`goroot/fmt_scan.go`) read `os.Stdin` through an
    // `io.Reader`, so a program that calls one links `os` too.
    let uses_scan = uses_fmt_scan(&main);
    let reached = reached_imports(&main);
    let uses_dir = reached.contains("path/filepath") || uses_os_dir(&main);
    let uses_os = uses_scan || uses_dir || reached.contains("os");
    if uses_dir || uses_full_fs(&main) {
        load_as("io/fs", FULL_FS, &mut loaded, &mut order)?;
    }
    // `strings.Reader` (`goroot/strings_reader.go`) is Go's own source, which
    // imports `errors`, `io` and `unicode/utf8`.
    let uses_reader = uses_strings_reader(&main);
    if uses_reader {
        for path in STRINGS_READER_DEPS {
            load_recursive(path, &mut loaded, &mut order)?;
        }
    }
    if uses_os {
        for path in OS_DEPS {
            load_recursive(path, &mut loaded, &mut order)?;
        }
    }
    if uses_dir {
        for path in OS_DIR_DEPS {
            load_recursive(path, &mut loaded, &mut order)?;
        }
    }
    if uses_scan {
        for path in FMT_SCAN_DEPS {
            load_recursive(path, &mut loaded, &mut order)?;
        }
    }
    let os_deps = order.len();
    for path in main.imports.clone() {
        load_recursive(&path, &mut loaded, &mut order)?;
    }
    // `main` keeps its own names, but its references to imported source packages
    // (`errors.New` → the qualified `errors.New`) are rewritten — before the
    // (already-qualified) packages are merged in.
    qualify(&mut main, "main", false);
    // Merge loaded packages (dependencies first) ahead of `main`'s own code, so
    // package-level initializers run before `main` does.
    let mut init_globals: Vec<Stmt> = Vec::new();
    // Where `os`'s initializers go: just after those of the packages it needs.
    let mut os_init_at = 0;
    // Every import path any linked package names, `main` included: a native
    // package's Go half (`strings.Cut`, `sort.Slice`, `math.Modf`) must be linked
    // when only an imported package — `regexp`, `html` — calls it.
    let mut imports: HashSet<String> = main.imports.iter().cloned().collect();
    for (i, path) in order.iter().enumerate() {
        let pkg = loaded.remove(path).expect("loaded package");
        imports.extend(pkg.imports.iter().cloned());
        init_globals.extend(pkg.main); // the package's init-order globals
        if i + 1 == os_deps {
            os_init_at = init_globals.len();
        }
        main.funcs.extend(pkg.funcs);
        main.types.extend(pkg.types);
        main.interfaces.extend(pkg.interfaces);
        main.defined.extend(pkg.defined);
    }
    // `fmt`'s scanning half: its tables follow every imported package's
    // initializers and precede the program's own globals.
    let fmt_init_at = init_globals.len();
    init_globals.extend(std::mem::take(&mut main.main));
    main.main = init_globals;
    if uses_scan {
        add_fmt_scan(&mut main, fmt_init_at)?;
    }
    // `strconv`'s Go half reaches `ErrSyntax`, so it is linked before the
    // check below that decides whether the error types are needed.
    if uses_strconv_source(&main) {
        add_strconv_source(&mut main)?;
    }
    // `fmt.Errorf` and the `strconv` conversions build real error values —
    // synthesize their types before `$stringify` so the helper picks up each
    // `Error()` method. The `strconv` sentinels are `errors.New`-shaped, so
    // `NumError` implies the `fmt.Errorf` types too.
    let strconv_errors = uses_strconv_error(&main);
    if uses_errorf(&main) || strconv_errors {
        add_errorf_type(&mut main);
    }
    if strconv_errors {
        add_num_error_type(&mut main);
    }
    if uses_recover(&main) {
        add_runtime_error_types(&mut main);
    }
    // `strings.Builder` is a *type* in a package whose functions are host
    // builtins, so it cannot arrive through the source-package path; it is
    // synthesized and qualified instead. Gated on the import, because a program
    // that never names `strings` cannot name the type either.
    if imports.contains("strings") {
        add_strings_builder(&mut main)?;
        add_strings_func(&mut main)?;
        add_strings_source(&mut main)?;
        if uses_reader {
            add_strings_reader(&mut main)?;
        }
    }
    // `os`'s files and standard streams the same way. Their initializers are
    // package-level vars, so they are spliced ahead of the program's own
    // globals — a `var out = os.Stdout` must see them already built.
    if uses_os {
        add_os_file(&mut main, os_init_at, uses_dir)?;
    }
    if imports.contains("sort") {
        add_sort_source(&mut main)?;
    }
    if uses_scan || imports.contains("math") {
        add_math_source(&mut main)?;
    }
    flatten_embedded_interfaces(&mut main);
    add_sort_search(&mut main);
    add_stringify(&mut main);
    Ok(main)
}

/// Fold each interface's embedded interfaces into its own method set, so
/// `io.RuneScanner` carries `ReadRune` from the `RuneReader` it embeds: a call
/// through it destructures `ReadRune`'s three results and a type satisfies it
/// only with both methods. Runs once every package is merged and qualified, so
/// an embed across packages (`io.Reader` in a user interface) resolves. The
/// predeclared `error` is `interface{ Error() string }`; a name that is no
/// interface (a constraint's `int`, `comparable`) adds nothing.
fn flatten_embedded_interfaces(prog: &mut Program) {
    fn collect(
        name: &str,
        decls: &HashMap<String, (Vec<String>, Vec<String>)>,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) {
        if !seen.insert(name.to_string()) {
            return;
        }
        if name == "error" {
            out.push(method_sig("Error", 0, &["string".to_string()]));
            return;
        }
        if let Some((methods, embeds)) = decls.get(name) {
            out.extend(methods.iter().cloned());
            for e in embeds {
                collect(e, decls, seen, out);
            }
        }
    }
    if prog.interfaces.iter().all(|i| i.embeds.is_empty()) {
        return;
    }
    let decls: HashMap<String, (Vec<String>, Vec<String>)> = prog
        .interfaces
        .iter()
        .map(|i| (i.name.clone(), (i.methods.clone(), i.embeds.clone())))
        .collect();
    for i in &mut prog.interfaces {
        let mut seen = HashSet::from([i.name.clone()]);
        let mut folded = Vec::new();
        for e in &i.embeds {
            collect(e, &decls, &mut seen, &mut folded);
        }
        for m in folded {
            if !i.methods.contains(&m) {
                i.methods.push(m);
            }
        }
    }
}

/// The names package `sort` declares in Go source (`goroot/sort.go`) rather
/// than as host builtins — each calls `Less` / `Swap` methods or a `less`
/// closure, which a host builtin cannot, or is a type. They are synthesized
/// and qualified under `sort`, and a program's `sort.<Name>` is rewritten to
/// the qualified identifier (`Qualifier::source_half`).
pub const SORT_SOURCE: &[&str] = &[
    "Sort",
    "Find",
    "Stable",
    "IsSorted",
    "Reverse",
    "Slice",
    "SliceStable",
    "SliceIsSorted",
    "Interface",
    "IntSlice",
    "Float64Slice",
    "StringSlice",
];

/// Synthesize package `sort`'s Go half — `Interface`, the `IntSlice` family,
/// and Go's own pdqsort / SymMerge (`goroot/sort.go`). It has to be Go's
/// algorithm: the order an unstable sort leaves equal elements in is output.
fn add_sort_source(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/sort.go"))?;
    qualify(&mut pkg, "sort", true);
    prog.types.append(&mut pkg.types);
    prog.interfaces.append(&mut pkg.interfaces);
    prog.defined.append(&mut pkg.defined);
    prog.funcs.append(&mut pkg.funcs);
    let inits = std::mem::take(&mut pkg.main);
    prog.main.splice(0..0, inits);
    Ok(())
}

/// Synthesize the rest of package `sort`: the binary searches and the
/// "is it already sorted" predicates.
///
/// Written in Go and parsed for the same reason `goroot/sort.go` is: `sort.Search`
/// takes a VM closure, which a host builtin cannot call.
/// The four that take no closure ride along in the same form rather than
/// becoming host builtins, so the whole package is described in one place and
/// the search halves cannot drift apart.
///
/// `Search` is Go's contract exactly: the smallest `i` in `[0, n)` for which
/// `f(i)` is true, and `n` when there is none — which is what makes
/// `SearchInts` answer `len(a)` for a value past the end rather than -1.
fn add_sort_search(prog: &mut Program) {
    let each: [(&str, &str); 7] = [
        (
            "$sortSearch",
            "func h(n int, f func(int) bool) int {\n\
             \ti, j := 0, n\n\
             \tfor i < j {\n\
             \t\tm := (i + j) / 2\n\
             \t\tif !f(m) {\n\t\t\ti = m + 1\n\t\t} else {\n\t\t\tj = m\n\t\t}\n\
             \t}\n\treturn i\n}\n",
        ),
        (
            "$searchInts",
            "func h(a []int, x int) int {\n\
             \ti, j := 0, len(a)\n\
             \tfor i < j {\n\t\tm := (i + j) / 2\n\
             \t\tif a[m] < x {\n\t\t\ti = m + 1\n\t\t} else {\n\t\t\tj = m\n\t\t}\n\
             \t}\n\treturn i\n}\n",
        ),
        (
            "$searchStrings",
            "func h(a []string, x string) int {\n\
             \ti, j := 0, len(a)\n\
             \tfor i < j {\n\t\tm := (i + j) / 2\n\
             \t\tif a[m] < x {\n\t\t\ti = m + 1\n\t\t} else {\n\t\t\tj = m\n\t\t}\n\
             \t}\n\treturn i\n}\n",
        ),
        (
            "$searchFloat64s",
            "func h(a []float64, x float64) int {\n\
             \ti, j := 0, len(a)\n\
             \tfor i < j {\n\t\tm := (i + j) / 2\n\
             \t\tif a[m] < x {\n\t\t\ti = m + 1\n\t\t} else {\n\t\t\tj = m\n\t\t}\n\
             \t}\n\treturn i\n}\n",
        ),
        (
            "$intsAreSorted",
            "func h(a []int) bool {\n\tfor i := 1; i < len(a); i++ {\n\
             \t\tif a[i] < a[i-1] {\n\t\t\treturn false\n\t\t}\n\t}\n\treturn true\n}\n",
        ),
        (
            "$stringsAreSorted",
            "func h(a []string) bool {\n\tfor i := 1; i < len(a); i++ {\n\
             \t\tif a[i] < a[i-1] {\n\t\t\treturn false\n\t\t}\n\t}\n\treturn true\n}\n",
        ),
        (
            "$float64sAreSorted",
            "func h(a []float64) bool {\n\tfor i := 1; i < len(a); i++ {\n\
             \t\tif a[i] < a[i-1] {\n\t\t\treturn false\n\t\t}\n\t}\n\treturn true\n}\n",
        ),
    ];
    for (name, body) in each {
        let src = format!("package p\n{body}");
        if let Ok(mut p) = crate::parse(&src) {
            if let Some(mut f) = p.funcs.pop() {
                f.name = name.to_string();
                prog.funcs.push(f);
            }
        }
    }
}

/// Whether any expression anywhere in `prog` — `main`'s body, every function
/// body, and every nested statement or sub-expression of either — satisfies
/// `pred`. Drives the "does this program need type X synthesized" questions.
fn program_has_expr(prog: &Program, pred: &dyn Fn(&Expr) -> bool) -> bool {
    fn in_expr(e: &Expr, pred: &dyn Fn(&Expr) -> bool) -> bool {
        if pred(e) {
            return true;
        }
        let sub = |e: &Expr| in_expr(e, pred);
        match e {
            Expr::Call { func, args, .. } => sub(func) || args.iter().any(sub),
            Expr::Selector { recv, .. } => sub(recv),
            Expr::Unary { rhs, .. } => sub(rhs),
            Expr::Binary { lhs, rhs, .. } => sub(lhs) || sub(rhs),
            Expr::Index { recv, index } => sub(recv) || sub(index),
            Expr::Slice {
                recv,
                low,
                high,
                max,
            } => {
                sub(recv)
                    || low.as_deref().is_some_and(sub)
                    || high.as_deref().is_some_and(sub)
                    || max.as_deref().is_some_and(sub)
            }
            Expr::StructLit { fields, .. } => fields.iter().any(|(_, v)| sub(v)),
            Expr::SliceLit { elems, .. } => elems.iter().any(sub),
            Expr::MapLit { pairs, .. } => pairs.iter().any(|(k, v)| sub(k) || sub(v)),
            Expr::FuncLit { body, .. } => body.iter().any(|s| in_stmt(s, pred)),
            _ => false,
        }
    }
    fn in_stmt(s: &Stmt, pred: &dyn Fn(&Expr) -> bool) -> bool {
        let ex = |e: &Expr| in_expr(e, pred);
        let st = |s: &Stmt| in_stmt(s, pred);
        match s {
            Stmt::ExprStmt(e) => ex(e),
            Stmt::Return(es, ..) => es.iter().any(ex),
            Stmt::Var { init, .. } => init.as_ref().is_some_and(ex),
            Stmt::Short { values, .. } => values.iter().any(ex),
            Stmt::Assign { target, value, .. } => ex(target) || ex(value),
            Stmt::AssignMulti {
                targets, values, ..
            } => targets.iter().chain(values).any(ex),
            Stmt::IncDec { target, .. } => ex(target),
            Stmt::If {
                init,
                cond,
                then,
                els,
                ..
            } => {
                init.as_deref().is_some_and(st)
                    || ex(cond)
                    || then.iter().any(st)
                    || els.iter().any(st)
            }
            Stmt::For {
                init,
                cond,
                post,
                body,
                ..
            } => {
                init.as_deref().is_some_and(st)
                    || cond.as_ref().is_some_and(ex)
                    || post.as_deref().is_some_and(st)
                    || body.iter().any(st)
            }
            Stmt::ForRange { iter, body, .. } => ex(iter) || body.iter().any(st),
            Stmt::Block(b) => b.iter().any(st),
            Stmt::Defer { call, .. } | Stmt::Go { call, .. } => ex(call),
            Stmt::Send { chan, val, .. } => ex(chan) || ex(val),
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
                        .any(|c| c.exprs.iter().any(ex) || c.body.iter().any(st))
                    || default.as_ref().is_some_and(|d| d.iter().any(st))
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
                    || cases.iter().any(|c| c.body.iter().any(st))
                    || default.as_ref().is_some_and(|d| d.iter().any(st))
            }
            Stmt::Select { cases, default, .. } => {
                cases.iter().any(|c| c.body.iter().any(st))
                    || default.as_ref().is_some_and(|d| d.iter().any(st))
            }
            _ => false,
        }
    }
    prog.main.iter().any(|s| in_stmt(s, pred))
        || prog
            .funcs
            .iter()
            .any(|f| f.body.iter().any(|s| in_stmt(s, pred)))
}

/// Whether `e` is the selector `pkg.name`.
fn is_selector(e: &Expr, pkg: &str, name: &str) -> bool {
    matches!(e, Expr::Selector { recv, field }
        if field == name && matches!(recv.as_ref(), Expr::Ident(p) if p == pkg))
}

/// Whether the program calls anything that yields a host-built error value —
/// `fmt.Errorf`, or a `strconv` conversion whose second result is one — which
/// drives synthesis of the error types those values use.
fn uses_errorf(prog: &Program) -> bool {
    /// `pkg.Func` calls that build an error value.
    const ERROR_MAKERS: &[(&str, &str)] = &[
        ("fmt", "Errorf"),
        ("strconv", "Atoi"),
        ("strconv", "ParseInt"),
        ("strconv", "ParseFloat"),
    ];
    // The selector itself, called or used as a value (`conv := strconv.Atoi`):
    // the walk reaches a call's callee too.
    program_has_expr(prog, &|e| {
        ERROR_MAKERS.iter().any(|(p, f)| is_selector(e, p, f))
    })
}

/// Whether the program can observe a `*strconv.NumError` — it either runs a
/// conversion that builds one, or names one of the sentinels such a value wraps.
fn uses_strconv_error(prog: &Program) -> bool {
    /// The `strconv` conversions whose second result is a `*NumError`.
    const PARSERS: &[&str] = &["Atoi", "ParseInt", "ParseUint", "ParseFloat", "ParseBool"];
    // Called or used as a value; the walk reaches a call's callee too.
    program_has_expr(prog, &|e| {
        PARSERS.iter().any(|f| is_selector(e, "strconv", f))
            || is_selector(e, "strconv", "ErrSyntax")
            || is_selector(e, "strconv", "ErrRange")
    })
}

/// The packages `goroot/os_file.go` imports, linked into every program that
/// imports `os`.
const OS_DEPS: &[&str] = &["io", "io/fs", "syscall"];

/// The names package `os` declares in Go source (`goroot/os_file.go`) rather
/// than as host builtins. A program's `os.<Name>` is rewritten to the
/// qualified identifier, the way [`SORT_SOURCE`] is. `Stdin` / `Stdout` /
/// `Stderr` are absent: the compiler resolves those selectors itself.
pub const OS_SOURCE: &[&str] = &[
    "File",
    "NewFile",
    "Open",
    "Create",
    "OpenFile",
    "ReadFile",
    "WriteFile",
    "Remove",
    "IsExist",
    "IsNotExist",
    "IsPermission",
    "ErrInvalid",
    "ErrPermission",
    "ErrExist",
    "ErrNotExist",
    "ErrClosed",
    "O_RDONLY",
    "O_WRONLY",
    "O_RDWR",
    "O_APPEND",
    "O_CREATE",
    "O_EXCL",
    "O_SYNC",
    "O_TRUNC",
    "SyscallError",
    "NewSyscallError",
    "Expand",
    "ExpandEnv",
    "LookupEnv",
    "Setenv",
    "Unsetenv",
    "Stat",
    "Lstat",
    "SameFile",
    "ReadDir",
    "Mkdir",
    "MkdirAll",
    "RemoveAll",
    "MkdirTemp",
    "CreateTemp",
    "TempDir",
    "Rename",
    "LinkError",
    "Symlink",
    "Readlink",
    "Chmod",
    "Chdir",
    "Getwd",
    "IsPathSeparator",
    "PathSeparator",
    "PathListSeparator",
    "DevNull",
    "ModeDir",
    "ModeAppend",
    "ModeExclusive",
    "ModeTemporary",
    "ModeSymlink",
    "ModeDevice",
    "ModeNamedPipe",
    "ModeSocket",
    "ModeSetuid",
    "ModeSetgid",
    "ModeCharDevice",
    "ModeSticky",
    "ModeIrregular",
    "ModeType",
    "ModePerm",
];

/// The first of [`OS_SOURCE`]'s names declared in `goroot/os_dir.go`; every
/// later one is too.
const OS_DIR_FROM: &str = "Stat";

/// The `*os.File` methods `goroot/os_dir.go` declares.
const OS_DIR_METHODS: &[&str] = &["Stat", "ReadDir", "Readdir", "Readdirnames"];

/// The packages `goroot/os_dir.go` imports beyond [`OS_DEPS`].
const OS_DIR_DEPS: &[&str] = &["errors", "path", "slices", "time"];

/// The key [`parse_package`] reads the whole `io/fs` (`goroot/fs_full.go`) under.
const FULL_FS: &str = "io/fs (full)";

/// Every package `prog` imports, directly or through another source package. A
/// package that does not resolve is reported when it is loaded.
fn reached_imports(prog: &Program) -> HashSet<String> {
    let mut reached = HashSet::new();
    let mut todo = prog.imports.clone();
    while let Some(path) = todo.pop() {
        if !reached.insert(path.clone()) || NATIVE.contains(&path.as_str()) {
            continue;
        }
        if let Ok(pkg) = parse_package(&path) {
            todo.extend(pkg.imports.iter().cloned());
        }
    }
    reached
}

/// Whether the program names `path`'s `name` for some `name` that `wanted`
/// accepts — in an expression, or in a declared type — under whatever name the
/// file imports the package as.
fn names_from(prog: &Program, path: &str, wanted: &dyn Fn(&str) -> bool) -> bool {
    let Some(alias) = prog
        .import_names
        .iter()
        .find_map(|(name, p)| (p == path).then_some(name.as_str()))
    else {
        return false;
    };
    let in_type = std::cell::Cell::new(false);
    let see = |ty: &str| {
        map_type_names(ty, &|name| {
            if name
                .split_once('.')
                .is_some_and(|(a, t)| a == alias && wanted(t))
            {
                in_type.set(true);
            }
            name.to_string()
        });
    };
    for f in &prog.funcs {
        f.params.iter().for_each(|p| see(&p.ty));
        f.results.iter().for_each(|r| see(r));
    }
    for t in &prog.types {
        t.fields.iter().for_each(|f| see(&f.ty));
    }
    prog.defined.iter().for_each(|(_, base)| see(base));
    in_type.get()
        || program_has_expr(prog, &|e| match e {
            Expr::Selector { recv, field } => {
                wanted(field) && matches!(&**recv, Expr::Ident(p) if p == alias)
            }
            Expr::FuncLit {
                params, results, ..
            } => {
                params.iter().for_each(|p| see(&p.ty));
                results.iter().for_each(|r| see(r));
                in_type.get()
            }
            _ => false,
        })
}

/// Whether the program uses the half of `os` in `goroot/os_dir.go`.
fn uses_os_dir(prog: &Program) -> bool {
    let from = OS_SOURCE
        .iter()
        .position(|n| *n == OS_DIR_FROM)
        .unwrap_or(OS_SOURCE.len());
    let aliased = |t: &str| matches!(t, "FileInfo" | "DirEntry");
    names_from(prog, "os", &|t| {
        OS_SOURCE[from..].contains(&t) || aliased(t)
    }) || prog.imports.iter().any(|p| p == "os")
        && program_has_expr(
            prog,
            &|e| matches!(e, Expr::Selector { field, .. } if OS_DIR_METHODS.contains(&field.as_str())),
        )
}

/// Whether the program names something of `io/fs` that the subset `os` reaches
/// (`goroot/fs.go`) does not declare.
fn uses_full_fs(prog: &Program) -> bool {
    names_from(prog, "io/fs", &|t| {
        !(t.starts_with("Mode") || t.starts_with("Err") || matches!(t, "FileMode" | "PathError"))
    })
}

/// Go's `os` declares `type PathError = fs.PathError` and `type FileMode =
/// fs.FileMode`. go-rs has no type aliases, so the linker resolves the two
/// names: a program's `os.PathError` *is* the `io/fs` type, which is what
/// `errors.As` matches and `%T` prints (`*fs.PathError`).
const OS_TYPE_ALIASES: &[(&str, &str)] = &[
    ("PathError", "io/fs.PathError"),
    ("FileMode", "io/fs.FileMode"),
    ("FileInfo", "io/fs.FileInfo"),
    ("DirEntry", "io/fs.DirEntry"),
];

/// Synthesize package `os`'s Go half: the `*os.File` type, `Open` /
/// `ReadFile` / `WriteFile` / `Remove` and the three standard streams. Its
/// package-level initializers are spliced in at `at` — after those of the
/// packages it imports ([`OS_DEPS`]), ahead of every other global, because a
/// user global may read `os.Stdout`.
fn add_os_file(prog: &mut Program, at: usize, dir: bool) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/os_file.go"))?;
    if dir {
        let mut half = crate::parse(include_str!("../goroot/os_dir.go"))?;
        pkg.import_names.append(&mut half.import_names);
        pkg.imports.append(&mut half.imports);
        pkg.types.append(&mut half.types);
        pkg.funcs.append(&mut half.funcs);
        pkg.main.append(&mut half.main);
    }
    qualify(&mut pkg, "os", true);
    prog.types.append(&mut pkg.types);
    prog.funcs.append(&mut pkg.funcs);
    let inits = std::mem::take(&mut pkg.main);
    prog.main.splice(at..at, inits);
    Ok(())
}

/// The packages `goroot/fmt_scan.go` imports beyond `os`'s ([`OS_DEPS`]),
/// linked into every program that calls one of `fmt`'s scanners.
const FMT_SCAN_DEPS: &[&str] = &["errors", "unicode/utf8"];

/// The names package `fmt` declares in Go source (`goroot/fmt_scan.go`): the
/// scanning family and its two interfaces. A program's `fmt.<Name>` is
/// rewritten to the qualified identifier, the way [`SORT_SOURCE`] is; the print
/// family stays host builtins.
pub const FMT_SOURCE: &[&str] = &[
    "Scan",
    "Scanln",
    "Scanf",
    "Sscan",
    "Sscanln",
    "Sscanf",
    "Fscan",
    "Fscanln",
    "Fscanf",
    "ScanState",
    "Scanner",
];

/// Whether the program names one of [`FMT_SOURCE`] — called, used as a value,
/// or as a type (`fmt.ScanState` in a custom `Scan` method's signature).
fn uses_fmt_scan(prog: &Program) -> bool {
    let named_in_type = |ty: &str| FMT_SOURCE.iter().any(|n| ty.contains(&format!("fmt.{n}")));
    program_has_expr(prog, &|e| {
        FMT_SOURCE.iter().any(|f| is_selector(e, "fmt", f))
    }) || prog
        .funcs
        .iter()
        .any(|f| f.params.iter().any(|p| named_in_type(&p.ty)))
}

/// Synthesize package `fmt`'s scanning half and qualify it under `fmt`. Its
/// package-level tables are spliced in at `at`, after the initializers of the
/// packages it imports.
fn add_fmt_scan(prog: &mut Program, at: usize) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/fmt_scan.go"))?;
    qualify(&mut pkg, "fmt", true);
    prog.types.append(&mut pkg.types);
    prog.funcs.append(&mut pkg.funcs);
    prog.interfaces.append(&mut pkg.interfaces);
    prog.defined.append(&mut pkg.defined);
    let inits = std::mem::take(&mut pkg.main);
    prog.main.splice(at..at, inits);
    Ok(())
}

/// The `strings` functions taking a function argument, synthesized from
/// `goroot/strings_func.go` as `$strings<Name>` — a host builtin cannot call the
/// VM closure they are handed. The compiler routes `strings.<Name>` to them.
pub const STRINGS_FUNC: &[&str] = &[
    "Map",
    "IndexFunc",
    "LastIndexFunc",
    "ContainsFunc",
    "TrimLeftFunc",
    "TrimRightFunc",
    "TrimFunc",
    "FieldsFunc",
];

fn add_strings_func(prog: &mut Program) -> Result<(), String> {
    let pkg = crate::parse(include_str!("../goroot/strings_func.go"))?;
    for mut f in pkg.funcs {
        if STRINGS_FUNC.contains(&f.name.as_str()) {
            f.name = format!("$strings{}", f.name);
            prog.funcs.push(f);
        }
    }
    Ok(())
}

/// The names package `strings` declares in Go source (`goroot/strings_source.go`)
/// rather than as host builtins: the functions with more than one result, the
/// ones Go builds on its own helpers, and the `Replacer` type. Rewritten and
/// qualified the way [`SORT_SOURCE`] is.
pub const STRINGS_SOURCE: &[&str] = &[
    "Cut",
    "CutPrefix",
    "CutSuffix",
    "SplitAfter",
    "SplitAfterN",
    "LastIndexAny",
    "Lines",
    "SplitSeq",
    "SplitAfterSeq",
    "FieldsSeq",
    "FieldsFuncSeq",
    "Replacer",
    "NewReplacer",
    "Reader",
    "NewReader",
];

/// The names package `math` declares in Go source (`goroot/math_source.go`)
/// rather than as host builtins — Go's own portable bodies, which also decide
/// the last bit of each result. Rewritten and qualified the way
/// [`SORT_SOURCE`] is.
pub const MATH_SOURCE: &[&str] = &[
    "Modf",
    "Frexp",
    "Ldexp",
    "Dim",
    "Remainder",
    "Log1p",
    "Expm1",
    "Gamma",
    "Erf",
    "Erfc",
    "Nextafter",
    "Nextafter32",
    "RoundToEven",
];

/// Synthesize package `math`'s Go half ([`MATH_SOURCE`]) and qualify it under
/// `math`. Its tables are package-level vars, spliced ahead of the program's
/// own globals.
fn add_math_source(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/math_source.go"))?;
    qualify(&mut pkg, "math", true);
    prog.funcs.append(&mut pkg.funcs);
    let inits = std::mem::take(&mut pkg.main);
    prog.main.splice(0..0, inits);
    Ok(())
}

/// The names package `strconv` declares in Go source
/// (`goroot/strconv_source.go`) rather than as host builtins: the unquoting
/// functions, which return several results, and the `Append*` family.
/// Rewritten and qualified the way [`SORT_SOURCE`] is.
pub const STRCONV_SOURCE: &[&str] = &[
    "Unquote",
    "UnquoteChar",
    "QuotedPrefix",
    "AppendBool",
    "AppendInt",
    "AppendUint",
    "AppendFloat",
    "AppendQuote",
    "AppendQuoteToASCII",
    "AppendQuoteToGraphic",
    "AppendQuoteRune",
    "AppendQuoteRuneToASCII",
    "AppendQuoteRuneToGraphic",
];

/// Whether the program names one of [`STRCONV_SOURCE`] — called or used as a
/// value. Only then is the Go half linked. `main` is already qualified here, so
/// the reference is the identifier `strconv.<Name>` rather than a selector.
fn uses_strconv_source(prog: &Program) -> bool {
    program_has_expr(prog, &|e| {
        matches!(e, Expr::Ident(n)
            if n.strip_prefix("strconv.").is_some_and(|f| STRCONV_SOURCE.contains(&f)))
    })
}

/// Synthesize package `strconv`'s Go half ([`STRCONV_SOURCE`]) and qualify
/// it under `strconv`.
fn add_strconv_source(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/strconv_source.go"))?;
    qualify(&mut pkg, "strconv", true);
    prog.funcs.append(&mut pkg.funcs);
    Ok(())
}

/// Synthesize package `strings`' Go half ([`STRINGS_SOURCE`]) and qualify it
/// under `strings`.
fn add_strings_source(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/strings_source.go"))?;
    qualify(&mut pkg, "strings", true);
    prog.types.append(&mut pkg.types);
    prog.funcs.append(&mut pkg.funcs);
    Ok(())
}

/// Synthesize `strings.Builder` and its method set from real Go source, then
/// qualify it under `strings` so the declaration is named exactly what a
/// program writes. See `goroot/strings_builder.go` for why the type cannot come
/// in through [`load_recursive`] like `errors` and `io` do.
fn add_strings_builder(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/strings_builder.go"))?;
    qualify(&mut pkg, "strings", true);
    prog.types.append(&mut pkg.types);
    prog.funcs.append(&mut pkg.funcs);
    Ok(())
}

/// The packages `goroot/strings_reader.go` imports.
const STRINGS_READER_DEPS: &[&str] = &["errors", "io", "unicode/utf8"];

/// Whether the program names `strings.Reader` — through `strings.NewReader`,
/// or as a type in a signature or a struct field. Only then is it linked,
/// with the packages it imports.
fn uses_strings_reader(prog: &Program) -> bool {
    if !prog.imports.iter().any(|p| p == "strings") {
        return false;
    }
    let named = |ty: &str| ty.contains("strings.Reader");
    program_has_expr(prog, &|e| {
        is_selector(e, "strings", "NewReader") || is_selector(e, "strings", "Reader")
    }) || prog
        .funcs
        .iter()
        .any(|f| f.params.iter().any(|p| named(&p.ty)) || f.results.iter().any(|t| named(t)))
        || prog
            .types
            .iter()
            .any(|t| t.fields.iter().any(|f| named(&f.ty)))
}

/// Synthesize `strings.Reader` from Go's own `strings/reader.go` and qualify it
/// under `strings`, the way [`add_strings_builder`] does the `Builder`.
fn add_strings_reader(prog: &mut Program) -> Result<(), String> {
    let mut pkg = crate::parse(include_str!("../goroot/strings_reader.go"))?;
    qualify(&mut pkg, "strings", true);
    prog.types.append(&mut pkg.types);
    prog.funcs.append(&mut pkg.funcs);
    Ok(())
}

/// Synthesize the three error types `fmt.Errorf` constructs, mirroring Go's
/// `fmt/errors.go`: a plain message error when the format wraps nothing, a
/// `wrapError` (`Unwrap() error`) for one `%w`, and a `wrapErrors`
/// (`Unwrap() []error`) for several. Each has a message field `s` returned by
/// `Error()`; the compiler picks the type at the `fmt.Errorf` call site from the
/// `%w` verbs in the format.
fn add_errorf_type(prog: &mut Program) {
    /// `func (e *T) name() ret { return e.field }`
    fn getter(ty: &str, name: &str, field: &str, ret: &str) -> Func {
        Func {
            name: name.to_string(),
            receiver: Some(Param {
                name: "e".to_string(),
                ty: format!("*{ty}"),
            }),
            params: vec![],
            variadic: false,
            results: vec![ret.to_string()],
            result_names: vec![String::new()],
            type_params: Vec::new(),
            body: vec![Stmt::Return(
                vec![Expr::Selector {
                    recv: Box::new(Expr::Ident("e".to_string())),
                    field: field.to_string(),
                }],
                0,
            )],
            line: 0,
        }
    }
    let msg = Param {
        name: "s".to_string(),
        ty: "string".to_string(),
    };
    for (ty, extra, unwrap_ret) in [
        ("$errorString", None, None),
        ("$wrapError", Some(("err", "error")), Some("error")),
        ("$wrapErrors", Some(("errs", "[]error")), Some("[]error")),
    ] {
        let mut fields = vec![msg.clone()];
        if let Some((name, fty)) = extra {
            fields.push(Param {
                name: name.to_string(),
                ty: fty.to_string(),
            });
        }
        prog.types.push(StructDecl {
            name: ty.to_string(),
            fields,
            embedded: Vec::new(),
            type_params: Vec::new(),
        });
        prog.funcs.push(getter(ty, "Error", "s", "string"));
        if let (Some((field, _)), Some(ret)) = (extra, unwrap_ret) {
            prog.funcs.push(getter(ty, "Unwrap", field, ret));
        }
    }
}

/// Synthesize `strconv.NumError` — the error type Go's `strconv` conversions
/// return — from Go's own `strconv/atoi.go`:
///
/// ```go
/// type NumError struct { Func, Num string; Err error }
/// func (e *NumError) Error() string {
///     return "strconv." + e.Func + ": " + "parsing " + Quote(e.Num) + ": " + e.Err.Error()
/// }
/// func (e *NumError) Unwrap() error { return e.Err }
/// ```
///
/// `strconv` is a native host package ([`NATIVE`]) because its parsers reach the
/// float runtime, so the one *source-level* type it exports is synthesized here
/// under its linked name instead of loaded from `goroot`. The host builds the
/// value ([`crate::host::stdlib::NUM_ERROR`]); this supplies the two methods, so
/// the message text, `errors.Is` (via `Unwrap`) and `errors.As` (via the type
/// tag) all come off the real type rather than a stand-in.
fn add_num_error_type(prog: &mut Program) {
    let ty = crate::host::stdlib::NUM_ERROR;
    let src = "package p\n\
        type NumError struct {\n\
        \tFunc string\n\
        \tNum  string\n\
        \tErr  error\n\
        }\n\
        func (e *NumError) Error() string {\n\
        \treturn \"strconv.\" + e.Func + \": \" + \"parsing \" + strconv.Quote(e.Num) + \": \" + e.Err.Error()\n\
        }\n\
        func (e *NumError) Unwrap() error {\n\
        \treturn e.Err\n\
        }\n";
    let Ok(mut p) = crate::parse(src) else { return };
    for t in &mut p.types {
        t.name = ty.to_string();
    }
    for f in &mut p.funcs {
        if let Some(r) = &mut f.receiver {
            r.ty = format!("*{ty}");
        }
    }
    prog.types.append(&mut p.types);
    prog.funcs.append(&mut p.funcs);
}

/// Whether the program calls `recover` — the one way it can hold the value a
/// run-time fault panics with.
fn uses_recover(prog: &Program) -> bool {
    program_has_expr(
        prog,
        &|e| matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident(n) if n == "recover")),
    )
}

/// Synthesize the `runtime` error types a run-time fault panics with, so the
/// value `recover()` returns is an `error` (`r.(error)` holds) whose `%v` is
/// its message and whose `%T` is Go's: `runtime.boundsError` for an index or
/// slice bound, `runtime.errorString` for a nil dereference or a division by
/// zero, `runtime.plainError` for a write to a nil map,
/// `*runtime.TypeAssertionError` for a failed assertion (runtime/error.go), and
/// `*runtime.PanicNilError` for `panic(nil)` (runtime/panic.go).
///
/// Go's `errorString` and `plainError` are `string` types and `boundsError`
/// keeps its operands to format later; each is a one-field struct holding the
/// finished message here, which only `%#v` could tell apart. The host builds
/// the values (`host::runtime_error_value`).
fn add_runtime_error_types(prog: &mut Program) {
    let src = "package runtime\n\
        type boundsError struct{ s string }\n\
        func (e boundsError) Error() string { return e.s }\n\
        func (e boundsError) RuntimeError() {}\n\
        type errorString struct{ s string }\n\
        func (e errorString) Error() string { return e.s }\n\
        func (e errorString) RuntimeError() {}\n\
        type plainError struct{ s string }\n\
        func (e plainError) Error() string { return e.s }\n\
        func (e plainError) RuntimeError() {}\n\
        type TypeAssertionError struct{ s string }\n\
        func (e *TypeAssertionError) Error() string { return e.s }\n\
        func (*TypeAssertionError) RuntimeError() {}\n\
        type PanicNilError struct{ s string }\n\
        func (*PanicNilError) Error() string { return \"runtime error: panic called with nil argument\" }\n\
        func (*PanicNilError) RuntimeError() {}\n";
    let Ok(mut p) = crate::parse(src) else { return };
    qualify(&mut p, "runtime", true);
    prog.types.append(&mut p.types);
    prog.funcs.append(&mut p.funcs);
}

/// Synthesize the `$stringify` helper — a type switch over every type with a
/// zero-argument `Error()`/`String()` method that calls it — so `fmt` prints
/// error and `Stringer` values via their method (Go's fmt interface handling).
/// The compiler wraps each `fmt.Print*`/`Sprint*` argument with a call to it.
///
/// Go's `fmt` applies the same rule to the exported fields of a struct it
/// prints (`printValue` calls `handleMethods` on any field it can take an
/// interface of), so a struct with such a field gets a case too: it returns a
/// display copy whose method-bearing fields are already rendered
/// (`$withFields`). An unexported field is printed as its plain value, as Go
/// cannot call a method through it.
fn add_stringify(prog: &mut Program) {
    // Every type that has `String()` / `Error()` — declared, or promoted from
    // an embedded field — with whether a *value* of it has the method (Go's
    // method-set rule: a pointer-receiver method belongs to `*T` only).
    let mut candidates: Vec<String> = prog.types.iter().map(|t| t.name.clone()).collect();
    candidates.extend(
        prog.funcs
            .iter()
            .filter_map(|f| f.receiver.as_ref())
            .map(|r| r.ty.trim_start_matches('*').to_string()),
    );
    candidates.sort();
    candidates.dedup();
    // type → (the method a value calls, the method a pointer calls); `Error`
    // is preferred over `String`, as `fmt` checks `error` first.
    let mut reach: Vec<(String, Option<&str>, &str)> = Vec::new();
    for ty in candidates {
        let error = method_reach(prog, &ty, "Error", 0);
        let string = method_reach(prog, &ty, "String", 0);
        let on_value = match (error, string) {
            (Some(true), _) => Some("Error"),
            (_, Some(true)) => Some("String"),
            _ => None,
        };
        let on_ptr = match (error, string) {
            (Some(_), _) => "Error",
            (_, Some(_)) => "String",
            _ => continue,
        };
        reach.push((ty, on_value, on_ptr));
    }
    if reach.is_empty() {
        return;
    }
    let shown = ShownTypes::new(prog, &reach);

    // `fmt` prints a slice or array element through its method too — `[]Color`
    // prints `[G B]` — and an element is not an operand the per-argument
    // helper sees. For each program type (a package's own are left alone) a
    // `$stringifyAll_T(xs []T) []any` sends the elements through `$stringify`,
    // and the compiler routes a `[]T` / `[N]T` operand through it; `[]any`
    // gets one too. Go source cannot name `$stringify`, so the call is written
    // against a placeholder and renamed in the parsed loop body.
    let mut all_types: Vec<String> = shown.any_method.iter().cloned().collect();
    all_types.extend(shown.rebuilt.iter().cloned());
    all_types.retain(|t| !t.contains('.'));
    all_types.sort();
    all_types.dedup();
    // A pointer to a defined scalar is a distinct dynamic type with its own
    // `$stringify` case, and a `[]*T` element is boxed as one only when the
    // helper's parameter says so: it gets a `$stringifyAll_ptr_T(xs []*T)`.
    let scalar_ptrs = all_types
        .iter()
        .filter(|t| prog.is_scalar_defined(t))
        .map(|t| (format!("*{t}"), format!("ptr_{t}")))
        .collect::<Vec<_>>();
    for (elem, name) in std::iter::once(("any".to_string(), "any".to_string()))
        .chain(all_types.iter().map(|t| (t.clone(), t.clone())))
        .chain(scalar_ptrs)
    {
        let src = format!(
            "package p\nfunc h(xs []{elem}) []any {{\n\tout := make([]any, len(xs))\n\tfor i := 0; i < len(xs); i++ {{\n\t\tout[i] = placeholder(xs[i])\n\t}}\n\treturn out\n}}\n"
        );
        let Ok(mut p) = crate::parse(&src) else {
            continue;
        };
        let Some(mut f) = p.funcs.pop() else { continue };
        for s in &mut f.body {
            if let Stmt::For { body, .. } = s {
                for s in body {
                    if let Stmt::Assign {
                        value: Expr::Call { func, .. },
                        ..
                    } = s
                    {
                        **func = Expr::Ident("$stringify".to_string());
                    }
                }
            }
        }
        // `fmt.Printf(f, xs...)`: the element's verb is a run-time fact, so
        // each keeps the operand beside the text (`$shown`).
        if name == "any" {
            let mut show = f.clone();
            for s in &mut show.body {
                let Stmt::For { body, .. } = s else { continue };
                for s in body {
                    if let Stmt::Assign {
                        value: text @ Expr::Call { .. },
                        ..
                    } = s
                    {
                        let Expr::Call { args, .. } = &*text else {
                            continue;
                        };
                        let args = vec![text.clone(), args[0].clone()];
                        *text = Expr::Call {
                            func: Box::new(Expr::Ident("$shown".to_string())),
                            args,
                            spread: false,
                            line: 0,
                        };
                    }
                }
            }
            show.name = "$showAll".to_string();
            prog.funcs.push(show);
        }
        f.name = format!("$stringifyAll_{name}");
        prog.funcs.push(f);
    }

    // A struct value and a pointer to one are distinct dynamic types: the value
    // has only its value-receiver methods, the pointer has them all. So a
    // struct's `T` case calls the method its value has, if any, and its `*T`
    // case the one the pointer has. So does a defined type, whose pointer
    // enters an interface tagged `*T`. Any other type has one tag for both.
    let call = |func: Expr, args: Vec<Expr>| Expr::Call {
        func: Box::new(func),
        args,
        spread: false,
        line: 0,
    };
    let method_call = |method: &str| {
        call(
            Expr::Selector {
                recv: Box::new(Expr::Ident("$t".to_string())),
                field: method.to_string(),
            },
            vec![],
        )
    };
    // The third element marks a `*T` arm whose method dereferences a nil
    // receiver ([`derefs_nil_receiver`]): `fmt`'s `catchPanic` prints a nil
    // pointer receiver's panic as `<nil>`. The arm returns the operand
    // unrendered instead, which prints the same.
    let mut arms: Vec<(String, Expr, bool)> = Vec::new();
    for (ty, on_value, on_ptr) in &reach {
        if !shown.structs.contains(ty.as_str()) && !prog.defined.iter().any(|(n, _)| n == ty) {
            arms.push((ty.clone(), method_call(on_ptr), false));
            continue;
        }
        let nil_guard = derefs_nil_receiver(prog, ty, on_ptr);
        if let Some(m) = on_value {
            arms.push((ty.clone(), method_call(m), false));
        }
        arms.push((format!("*{ty}"), method_call(on_ptr), nil_guard));
    }
    // A struct that prints some field through a method: `$withFields($t,
    // "F", rendered, …)` copies it with those fields replaced. The pointer
    // gets the same case unless it has a method of its own.
    let mut rebuilt: Vec<&String> = shown.rebuilt.iter().collect();
    rebuilt.sort();
    for ty in rebuilt {
        let Some(decl) = prog.types.iter().find(|t| &t.name == ty) else {
            continue;
        };
        let mut args = vec![Expr::Ident("$t".to_string())];
        for f in &decl.fields {
            let Some(each) = shown.field_rendering(&f.name, &f.ty) else {
                continue;
            };
            let field = Expr::Selector {
                recv: Box::new(Expr::Ident("$t".to_string())),
                field: f.name.clone(),
            };
            let helper = match each {
                Some(elem) => format!("$stringifyAll_{elem}"),
                None => "$stringify".to_string(),
            };
            args.push(Expr::Str(f.name.clone()));
            args.push(call(Expr::Ident(helper), vec![field]));
        }
        let rebuild = call(Expr::Ident("$withFields".to_string()), args);
        arms.push((ty.clone(), rebuild.clone(), false));
        if !shown.any_method.contains(ty) {
            arms.push((format!("*{ty}"), rebuild, false));
        }
    }
    // A slice of such a type held in an interface renders element by element,
    // as a slice operand does.
    for t in &all_types {
        let name = format!("$stringifyAll_{t}");
        if !prog.funcs.iter().any(|f| f.name == name) {
            continue;
        }
        let helper = Expr::Ident(name);
        arms.push((
            format!("[]{t}"),
            call(helper, vec![Expr::Ident("$t".to_string())]),
            false,
        ));
    }
    // So does a slice of interfaces, whatever its elements hold.
    let ifaces = prog.interfaces.iter().map(|i| i.name.clone());
    for t in ["any".to_string(), "error".to_string()]
        .into_iter()
        .chain(ifaces.filter(|n| !n.contains(['.', '{', '$'])))
    {
        arms.push((
            format!("[]{t}"),
            call(
                Expr::Ident("$stringifyAll_any".to_string()),
                vec![Expr::Ident("$t".to_string())],
            ),
            false,
        ));
    }
    let cases: Vec<TypeSwitchCase> = arms
        .into_iter()
        .map(|(ty, value, nil_guard)| {
            let mut body = Vec::new();
            if nil_guard {
                body.push(Stmt::If {
                    init: None,
                    cond: Expr::Binary {
                        op: BinOp::Eq,
                        lhs: Box::new(Expr::Ident("$t".to_string())),
                        rhs: Box::new(Expr::Ident("nil".to_string())),
                    },
                    then: vec![Stmt::Return(vec![Expr::Ident("$v".to_string())], 0)],
                    els: Vec::new(),
                    line: 0,
                });
            }
            body.push(Stmt::Return(vec![value], 0));
            TypeSwitchCase {
                types: vec![ty],
                body,
            }
        })
        .collect();
    prog.funcs.push(Func {
        name: "$stringify".to_string(),
        receiver: None,
        params: vec![Param {
            name: "$v".to_string(),
            ty: "any".to_string(),
        }],
        variadic: false,
        results: vec!["any".to_string()],
        result_names: vec![String::new()],
        type_params: Vec::new(),
        body: vec![
            Stmt::TypeSwitch {
                init: None,
                bind: Some("$t".to_string()),
                expr: Expr::Ident("$v".to_string()),
                cases,
                default: None,
                line: 0,
            },
            Stmt::Return(vec![Expr::Ident("$v".to_string())], 0),
        ],
        line: 0,
    });
}

/// Which types `fmt` prints through a method, as `add_stringify` sees them.
struct ShownTypes {
    /// Every struct type name.
    structs: HashSet<String>,
    /// Types a *value* of which has `String()` / `Error()`.
    on_value: HashSet<String>,
    /// Types whose value or pointer has one.
    any_method: HashSet<String>,
    /// Interface types, whose dynamic value decides at run time.
    interfaces: HashSet<String>,
    /// Structs without a method of their own on the value that print some
    /// exported field through one — directly, or through a nested struct.
    rebuilt: HashSet<String>,
}

impl ShownTypes {
    fn new(prog: &Program, reach: &[(String, Option<&str>, &str)]) -> ShownTypes {
        let mut interfaces: HashSet<String> =
            prog.interfaces.iter().map(|i| i.name.clone()).collect();
        interfaces.extend(["any", "error", "fmt.Stringer"].map(str::to_string));
        let mut shown = ShownTypes {
            structs: prog.types.iter().map(|t| t.name.clone()).collect(),
            on_value: reach
                .iter()
                .filter(|(_, v, _)| v.is_some())
                .map(|(t, _, _)| t.clone())
                .collect(),
            any_method: reach.iter().map(|(t, _, _)| t.clone()).collect(),
            interfaces,
            rebuilt: HashSet::new(),
        };
        loop {
            let grew: Vec<String> = prog
                .types
                .iter()
                .filter(|t| !shown.on_value.contains(&t.name) && !shown.rebuilt.contains(&t.name))
                .filter(|t| {
                    t.fields
                        .iter()
                        .any(|f| shown.field_rendering(&f.name, &f.ty).is_some())
                })
                .map(|t| t.name.clone())
                .collect();
            if grew.is_empty() {
                return shown;
            }
            shown.rebuilt.extend(grew);
        }
    }

    /// How `fmt` renders field `name` of written type `fty` when that differs
    /// from the plain value: `Some(None)` through `$stringify`,
    /// `Some(Some(elem))` element-wise through `$stringifyAll_elem`, `None`
    /// plainly — an unexported field, or one whose type has no method.
    fn field_rendering(&self, name: &str, fty: &str) -> Option<Option<String>> {
        if !name.starts_with(|c: char| c.is_uppercase()) {
            return None;
        }
        let shows = |t: &str| match t.strip_prefix('*') {
            Some(inner) => self.any_method.contains(inner),
            None => {
                self.on_value.contains(t)
                    || self.rebuilt.contains(t)
                    || self.interfaces.contains(t)
                    || t.starts_with("interface{")
            }
        };
        // `[]E` and `[N]E` both split at the first `]`.
        match fty.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((_, elem)) => {
                let base = elem.trim_start_matches('*');
                // Interface elements carry their dynamic types, so the one
                // `[]any` helper serves them; a package's own types have none.
                let helper = match self.interfaces.contains(base) {
                    true => "any",
                    false => base,
                };
                (shows(elem) && !helper.contains('.')).then(|| Some(helper.to_string()))
            }
            None => shows(fty).then_some(None),
        }
    }
}

/// Whether calling `method` on a nil `*ty` panics. It does through a value
/// receiver and through promotion, both of which read the pointee. A pointer
/// receiver the method never names, or compares with `nil`, is a method
/// written to take one.
fn derefs_nil_receiver(prog: &Program, ty: &str, method: &str) -> bool {
    let declared = prog.funcs.iter().find(|f| {
        f.name == method
            && f.receiver
                .as_ref()
                .is_some_and(|r| r.ty.strip_prefix('*') == Some(ty))
    });
    let Some(f) = declared else { return true };
    let recv = f.receiver.as_ref().map_or("", |r| r.name.as_str());
    let mut named = HashSet::new();
    let mut nil_checked = false;
    for s in &f.body {
        free_stmt(s, &mut HashSet::new(), &mut named);
        walk_stmt_exprs(s, &mut |e| nil_checked |= compares_nil(e, recv));
    }
    named.contains(recv) && !nil_checked
}

/// Whether `e` holds the comparison `name == nil` or `name != nil`.
fn compares_nil(e: &Expr, name: &str) -> bool {
    let Expr::Binary { op, lhs, rhs } = e else {
        return false;
    };
    let is = |e: &Expr, n: &str| matches!(e, Expr::Ident(i) if i == n);
    matches!(op, BinOp::Eq | BinOp::Ne) && is(lhs, name) && is(rhs, "nil")
        || compares_nil(lhs, name)
        || compares_nil(rhs, name)
}

/// Whether type `ty` has a zero-argument `method` — `Some(on_value)` with
/// whether a value of `ty` has it, `None` when neither `ty` nor `*ty` does. A
/// declared method is on the value unless its receiver is a pointer; otherwise
/// the first embedded field that supplies it promotes it — an embedded `*T`
/// onto the value too, an embedded `T` only as `T`'s value has it — when Go
/// promotes it at all: two fields supplying it at one depth, or a field of
/// that name shallower, leave the type without it ([`Program::promotes_method`]).
fn method_reach(prog: &Program, ty: &str, method: &str, depth: usize) -> Option<bool> {
    let declared = prog.funcs.iter().find_map(|f| {
        let r = f.receiver.as_ref()?;
        (f.name == method && f.params.is_empty() && r.ty.trim_start_matches('*') == ty)
            .then(|| !r.ty.starts_with('*'))
    });
    if declared.is_some() || depth > 8 {
        return declared;
    }
    if !prog.promotes_method(ty, method) {
        return None;
    }
    let t = prog.types.iter().find(|t| t.name == ty)?;
    t.fields.iter().find_map(|f| {
        if !t.is_embedded(&f.name) {
            return None; // a named field, not an embedded one
        }
        let inner = f.ty.trim_start_matches('*');
        let on_value = method_reach(prog, inner, method, depth + 1)?;
        Some(f.ty.starts_with('*') || on_value)
    })
}

thread_local! {
    /// Every package parsed so far, by import path: a composite literal of an
    /// imported type asks for its declarations before the linker loads it.
    static PARSED: RefCell<HashMap<String, Rc<Program>>> = RefCell::new(HashMap::new());
}

/// Resolve and parse package `path`, unqualified.
fn parse_package(path: &str) -> Result<Rc<Program>, String> {
    if let Some(p) = PARSED.with(|c| c.borrow().get(path).cloned()) {
        return Ok(p);
    }
    let src = match path {
        FULL_FS => include_str!("../goroot/fs_full.go").to_string(),
        _ => resolve_source(path)
            .ok_or_else(|| format!("go-rs: cannot find package `{path}` (not vendored)"))?,
    };
    let prog = Rc::new(crate::parse(&src).map_err(|e| format!("{e} (in package `{path}`)"))?);
    PARSED.with(|c| c.borrow_mut().insert(path.to_string(), Rc::clone(&prog)));
    Ok(prog)
}

/// The base of `type name <base>` in package `path`, spelled as a file importing
/// the package as `alias` would write it. `None` when `name` is declared over a
/// struct or an interface, or not at all.
pub fn defined_base(path: &str, alias: &str, name: &str) -> Option<String> {
    if NATIVE.contains(&path) {
        return None;
    }
    let pkg = parse_package(path).ok()?;
    let find = |n: &str| pkg.defined.iter().find(|(d, _)| d == n).map(|(_, b)| b);
    let mut base = find(name)?;
    while let Some(next) = find(base).filter(|n| *n != base) {
        base = next;
    }
    let own = pkg
        .types
        .iter()
        .map(|t| t.name.clone())
        .chain(pkg.interfaces.iter().map(|i| i.name.clone()))
        .chain(pkg.defined.iter().map(|(n, _)| n.clone()))
        .collect();
    let q = Qualifier {
        path: alias.to_string(),
        own,
        aliases: HashMap::new(),
        natives: HashMap::new(),
        source_half: HashMap::new(),
    };
    Some(q.qual_type(base))
}

/// Load `path` and its (source) imports depth-first, qualifying each package's
/// names, recording load order (dependencies before dependents).
fn load_recursive(
    path: &str,
    loaded: &mut HashMap<String, Program>,
    order: &mut Vec<String>,
) -> Result<(), String> {
    load_as(path, path, loaded, order)
}

/// [`load_recursive`] with package `path` read from the vendored key `source`.
fn load_as(
    path: &str,
    source: &str,
    loaded: &mut HashMap<String, Program>,
    order: &mut Vec<String>,
) -> Result<(), String> {
    if NATIVE.contains(&path) || loaded.contains_key(path) {
        return Ok(());
    }
    let mut prog = parse_package(source)?.as_ref().clone();
    // Load this package's own imports first.
    for dep in prog.imports.clone() {
        load_recursive(&dep, loaded, order)?;
    }
    qualify(&mut prog, path, true);
    loaded.insert(path.to_string(), prog);
    order.push(path.to_string());
    Ok(())
}

/// Rewrite a package's top-level names — funcs, types, methods, and
/// package-level vars/consts — and every reference to them, to their qualified
/// `path.Name` form, and rewrite `alias.X` selectors on imported source packages
/// to `importpath.X`.
fn qualify(prog: &mut Program, path: &str, rename: bool) {
    // The package's own top-level names — only qualified when `rename` (an
    // imported package); `main` keeps its own names, rewriting only references
    // into imported source packages.
    let mut own: HashSet<String> = HashSet::new();
    if rename {
        for f in &prog.funcs {
            if f.receiver.is_none() {
                own.insert(f.name.clone());
            }
        }
        for t in &prog.types {
            if !is_anon_struct(&t.name) {
                own.insert(t.name.clone());
            }
        }
        for (name, _) in &prog.defined {
            own.insert(name.clone());
        }
        for i in &prog.interfaces {
            // An anonymous interface (`interface{ Unwrap() error }`) is named by
            // its method set, not by the package — every package that writes the
            // same one means the same type, so it is never qualified.
            if !is_anon_iface(&i.name) {
                own.insert(i.name.clone());
            }
        }
        for s in &prog.main {
            if let Stmt::Var { name, .. } = s {
                own.insert(name.clone());
            }
        }
        for (pkg, name) in INTRINSICS {
            if *pkg == path {
                own.insert((*name).to_string());
            }
        }
    }
    // alias → import path. A native package stays a selector on its own name,
    // which is what the compiler resolves, whatever name the file binds it to.
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut natives: HashMap<String, String> = HashMap::new();
    for (name, p) in &prog.import_names {
        if NATIVE.contains(&p.as_str()) {
            natives.insert(name.clone(), p.clone());
        } else {
            aliases.insert(name.clone(), p.clone());
        }
    }
    // alias → the names a native package declares in Go source instead
    // (`sort.Sort`, `sort.IntSlice`): a reference to one of those is rewritten
    // like a source package's, and every other name stays a host selector.
    let mut source_half: HashMap<String, &'static [&'static str]> = HashMap::new();
    for p in &prog.imports {
        let names = match p.as_str() {
            "sort" => SORT_SOURCE,
            "strings" => STRINGS_SOURCE,
            "math" => MATH_SOURCE,
            "strconv" => STRCONV_SOURCE,
            "os" => OS_SOURCE,
            "fmt" => FMT_SOURCE,
            _ => continue,
        };
        source_half.insert(p.clone(), names);
    }

    let mut q = Qualifier {
        path: path.to_string(),
        own,
        aliases,
        natives,
        source_half,
    };

    // Qualify declarations (only for imported packages) and rewrite references
    // (always) — types, then funcs, then package-init statements.
    for t in &mut prog.types {
        if is_anon_struct(&t.name) {
            t.name = q.qual_type(&t.name);
        } else if rename {
            t.name = q.qual(&t.name);
        }
        let shadowed = q.shadow(&t.type_params);
        for f in &mut t.fields {
            f.ty = q.qual_type(&f.ty);
        }
        q.own.extend(shadowed);
    }
    // `type Name <base>` over a non-struct base: named like any own type, and
    // its base may itself name one.
    for (name, base) in &mut prog.defined {
        if rename {
            *name = q.qual(name);
        }
        *base = q.qual_type(base);
    }
    for i in &mut prog.interfaces {
        if rename && !is_anon_iface(&i.name) {
            i.name = q.qual(&i.name);
        }
        for e in &mut i.embeds {
            *e = q.qual_type(e);
        }
        // A method's result types are qualified like a func's, so the set
        // `context/1:lazyFlag` reads `context/1:regexp.lazyFlag` and matches the
        // signature a concrete type's method records.
        for m in &mut i.methods {
            if let Some((head, res)) = m.split_once(':') {
                if !res.is_empty() {
                    let res: Vec<String> = res.split(',').map(|r| q.qual_type(r)).collect();
                    *m = format!("{head}:{}", res.join(","));
                }
            }
        }
    }
    for f in &mut prog.funcs {
        if rename && f.receiver.is_none() {
            f.name = q.qual(&f.name);
        }
        if let Some(r) = &mut f.receiver {
            r.ty = q.qual_type(&r.ty);
        }
        let shadowed = q.shadow(&f.type_params);
        for p in &mut f.params {
            p.ty = q.qual_type(&p.ty);
        }
        for r in &mut f.results {
            *r = q.qual_type(r);
        }
        // The receiver, parameters and named results are bound in the body, so
        // one that shares a package-level name (`func NewEncoding(encoder
        // string)` beside `type encoder struct`) is not rewritten to it — the
        // same scoping a function literal gets.
        let mut bound: HashSet<String> = f
            .receiver
            .iter()
            .chain(&f.params)
            .map(|p| p.name.clone())
            .chain(f.result_names.iter().cloned())
            .filter(|n| !n.is_empty())
            .collect();
        q.stmts(&mut f.body, &mut bound);
        q.own.extend(shadowed);
    }
    for s in &mut prog.main {
        q.stmt(s, &mut HashSet::new());
        if rename {
            if let Stmt::Var { name, .. } = s {
                *name = q.qual(name);
            }
        }
    }
}

/// Rewrite each type name (`T`, `pkg.T`) in the type string `ty` with `f`. The
/// field names of an anonymous struct are not types and are left alone, and an
/// anonymous interface is a method set, the same type in every package.
fn map_type_names(ty: &str, f: &dyn Fn(&str) -> String) -> String {
    /// The byte length of the `{ … }` group `s` starts with.
    fn braces(s: &str) -> usize {
        let mut depth = 0;
        for (i, c) in s.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return i + 1;
            }
        }
        s.len()
    }
    let word_len = |s: &str| {
        s.find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(s.len())
    };
    let starts_word = |s: &str| s.starts_with(|c: char| c.is_alphabetic() || c == '_');
    let mut out = String::with_capacity(ty.len());
    let mut rest = ty;
    while let Some(c) = rest.chars().next() {
        if let Some(body) = rest.strip_prefix("struct{") {
            let end = braces(&rest[6..]) - 2;
            let mut fields = Vec::new();
            let (mut depth, mut from) = (0i32, 0);
            let inner = &body[..end];
            for (i, c) in inner.char_indices().chain([(inner.len(), ';')]) {
                match c {
                    '{' | '(' | '[' => depth += 1,
                    '}' | ')' | ']' => depth -= 1,
                    ';' if depth == 0 => {
                        let field = inner[from..i].trim();
                        fields.push(match field.split_once(' ') {
                            Some((name, t)) => format!("{name} {}", map_type_names(t, f)),
                            None => field.to_string(),
                        });
                        from = i + 1;
                    }
                    _ => {}
                }
            }
            out.push_str(&format!("struct{{{}}}", fields.join("; ")));
            rest = &body[end + 1..];
        } else if rest.starts_with("interface{") {
            let n = "interface".len();
            let end = n + braces(&rest[n..]);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if starts_word(rest) {
            let mut n = word_len(rest);
            if rest[n..].starts_with('.') && starts_word(&rest[n + 1..]) {
                n += 1 + word_len(&rest[n + 1..]);
            }
            out.push_str(&f(&rest[..n]));
            rest = &rest[n..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Whether `name` is the parser's name for an anonymous struct type, which is
/// identified by its fields rather than by the package that writes it.
fn is_anon_struct(name: &str) -> bool {
    name.starts_with("struct{")
}

/// Name-qualification walker for one package.
struct Qualifier {
    path: String,
    own: HashSet<String>,
    aliases: HashMap<String, String>,
    /// The name the file binds each native package to → the package's own.
    natives: HashMap<String, String>,
    source_half: HashMap<String, &'static [&'static str]>,
}

impl Qualifier {
    /// Take the package-level names a declaration's type parameters shadow
    /// (`func N[Int intType](n Int) Int` beside `func Int() int`) out of `own`
    /// and return them, for the caller to put back after the declaration.
    fn shadow(&mut self, type_params: &[String]) -> Vec<String> {
        type_params
            .iter()
            .filter_map(|t| self.own.take(t))
            .collect()
    }

    fn qual(&self, name: &str) -> String {
        format!("{}.{}", self.path, name)
    }

    /// Qualify every type name a type string mentions — an own type, or an
    /// `alias.T` of an imported package — at any depth: `map[string][]T`,
    /// `func(*T) error`, `chan struct{ p T }`.
    fn qual_type(&self, ty: &str) -> String {
        map_type_names(ty, &|name| self.qual_type_name(name))
    }

    /// Qualify one type name, `T` or `alias.T`.
    fn qual_type_name(&self, name: &str) -> String {
        if let Some((a, t)) = name.split_once('.') {
            if let Some(p) = self.aliases.get(a) {
                return format!("{p}.{t}");
            }
            let a = self.natives.get(a).map_or(a, String::as_str);
            // `os.PathError` / `os.FileMode`: aliases of `io/fs` types.
            if self
                .source_half
                .get(a)
                .is_some_and(|names| *names == OS_SOURCE)
            {
                if let Some((_, target)) = OS_TYPE_ALIASES.iter().find(|(n, _)| *n == t) {
                    return target.to_string();
                }
            }
            return format!("{a}.{t}");
        }
        if self.own.contains(name) {
            return self.qual(name);
        }
        name.to_string()
    }

    fn stmts(&self, body: &mut [Stmt], bound: &mut HashSet<String>) {
        for s in body {
            self.stmt(s, bound);
        }
    }

    fn stmt(&self, s: &mut Stmt, bound: &mut HashSet<String>) {
        match s {
            Stmt::Var { ty, init, name, .. } => {
                if let Some(t) = ty {
                    *t = self.qual_type(t);
                }
                if let Some(e) = init {
                    self.expr(e, bound);
                }
                bound.insert(name.clone());
            }
            Stmt::Short { names, values, .. } => {
                for v in values {
                    self.expr(v, bound);
                }
                for n in names {
                    bound.insert(n.clone());
                }
            }
            Stmt::Assign { target, value, .. } => {
                self.expr(target, bound);
                self.expr(value, bound);
            }
            Stmt::AssignMulti {
                targets, values, ..
            } => {
                targets.iter_mut().for_each(|e| self.expr(e, bound));
                values.iter_mut().for_each(|e| self.expr(e, bound));
            }
            Stmt::IncDec { target, .. } => self.expr(target, bound),
            Stmt::ExprStmt(e) => self.expr(e, bound),
            Stmt::Return(vs, _) => vs.iter_mut().for_each(|e| self.expr(e, bound)),
            Stmt::If {
                init,
                cond,
                then,
                els,
                ..
            } => {
                if let Some(i) = init {
                    self.stmt(i, bound);
                }
                self.expr(cond, bound);
                self.stmts(then, &mut bound.clone());
                self.stmts(els, &mut bound.clone());
            }
            Stmt::For {
                init,
                cond,
                post,
                body,
                ..
            } => {
                let mut inner = bound.clone();
                if let Some(i) = init {
                    self.stmt(i, &mut inner);
                }
                if let Some(c) = cond {
                    self.expr(c, &inner);
                }
                if let Some(p) = post {
                    self.stmt(p, &mut inner);
                }
                self.stmts(body, &mut inner);
            }
            Stmt::ForRange {
                key,
                val,
                iter,
                body,
                ..
            } => {
                self.expr(iter, bound);
                let mut inner = bound.clone();
                inner.extend(key.iter().cloned());
                inner.extend(val.iter().cloned());
                self.stmts(body, &mut inner);
            }
            Stmt::Go { call, .. } | Stmt::Defer { call, .. } => self.expr(call, bound),
            Stmt::Send { chan, val, .. } => {
                self.expr(chan, bound);
                self.expr(val, bound);
            }
            Stmt::Select { cases, default, .. } => {
                for c in cases {
                    match &mut c.comm {
                        SelectComm::Recv {
                            chan,
                            bind,
                            ok_bind,
                            ..
                        } => {
                            self.expr(chan, bound);
                            for b in [bind, ok_bind].into_iter().flatten() {
                                bound.insert(b.clone());
                            }
                        }
                        SelectComm::Send { chan, val } => {
                            self.expr(chan, bound);
                            self.expr(val, bound);
                        }
                    }
                    self.stmts(&mut c.body, &mut bound.clone());
                }
                if let Some(d) = default {
                    self.stmts(d, &mut bound.clone());
                }
            }
            Stmt::Switch {
                init,
                tag,
                cases,
                default,
                ..
            } => {
                let mut inner = bound.clone();
                if let Some(i) = init {
                    self.stmt(i, &mut inner);
                }
                if let Some(t) = tag {
                    self.expr(t, &inner);
                }
                for c in cases {
                    c.exprs.iter_mut().for_each(|e| self.expr(e, &inner));
                    self.stmts(&mut c.body, &mut inner.clone());
                }
                if let Some(d) = default {
                    self.stmts(d, &mut inner.clone());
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
                let mut inner = bound.clone();
                if let Some(i) = init {
                    self.stmt(i, &mut inner);
                }
                self.expr(expr, &inner);
                if let Some(b) = bind {
                    inner.insert(b.clone());
                }
                for c in cases {
                    for t in &mut c.types {
                        *t = self.qual_type(t);
                    }
                    self.stmts(&mut c.body, &mut inner.clone());
                }
                if let Some(d) = default {
                    self.stmts(d, &mut inner.clone());
                }
            }
            Stmt::Block(b) => self.stmts(b, &mut bound.clone()),
            Stmt::Fallthrough(_)
            | Stmt::Break(..)
            | Stmt::Continue(..)
            | Stmt::Goto(..)
            | Stmt::Label(..) => {}
        }
    }

    fn expr(&self, e: &mut Expr, bound: &HashSet<String>) {
        match e {
            Expr::Instantiate { name, targs } => {
                for t in targs {
                    *t = self.qual_type(t);
                }
                if !bound.contains(name) && self.own.contains(name) {
                    *name = self.qual(name);
                }
            }
            // A bare identifier referring to this package's own top-level name.
            Expr::Ident(n) => {
                if !bound.contains(n) && self.own.contains(n) {
                    *n = self.qual(n);
                } else if n.contains(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')) {
                    // The conversion `(*T)(x)` or `[]T(x)`, parsed as a call of
                    // the type's text.
                    *n = self.qual_type(n);
                }
            }
            // `alias.field` on an imported source package → a qualified identifier.
            Expr::Selector { recv, field } => {
                if let Expr::Ident(a) = recv.as_mut() {
                    if !bound.contains(a) {
                        if let Some(p) = self.natives.get(a) {
                            a.clone_from(p);
                        }
                        if let Some(p) = self.aliases.get(a) {
                            *e = Expr::Ident(format!("{p}.{field}"));
                            return;
                        }
                        if self
                            .source_half
                            .get(a)
                            .is_some_and(|names| names.contains(&field.as_str()))
                        {
                            *e = Expr::Ident(format!("{a}.{field}"));
                            return;
                        }
                    }
                }
                self.expr(recv, bound);
            }
            Expr::Unary { rhs, .. } => self.expr(rhs, bound),
            Expr::Binary { lhs, rhs, .. } => {
                self.expr(lhs, bound);
                self.expr(rhs, bound);
            }
            Expr::Call { func, args, .. } => {
                self.expr(func, bound);
                args.iter_mut().for_each(|a| self.expr(a, bound));
            }
            Expr::Index { recv, index } => {
                self.expr(recv, bound);
                self.expr(index, bound);
            }
            Expr::Slice {
                recv,
                low,
                high,
                max,
            } => {
                self.expr(recv, bound);
                for e in [low, high, max].into_iter().flatten() {
                    self.expr(e, bound);
                }
            }
            Expr::TypeAssert { expr, ty } => {
                self.expr(expr, bound);
                if ty != "type" {
                    *ty = self.qual_type(ty);
                }
            }
            Expr::SliceLit { elem_ty, elems, .. } => {
                *elem_ty = self.qual_type(elem_ty);
                elems.iter_mut().for_each(|e| self.expr(e, bound));
            }
            Expr::MapLit {
                key_ty,
                val_ty,
                pairs,
            } => {
                *key_ty = self.qual_type(key_ty);
                *val_ty = self.qual_type(val_ty);
                for (k, v) in pairs {
                    self.expr(k, bound);
                    self.expr(v, bound);
                }
            }
            Expr::StructLit { type_name, fields } => {
                *type_name = self.qual_type(type_name);
                for (_, v) in fields {
                    self.expr(v, bound);
                }
            }
            Expr::Make {
                elem_ty,
                len,
                cap,
                elem_zero,
                ..
            } => {
                *elem_ty = self.qual_type(elem_ty);
                for b in [len, cap].into_iter().flatten() {
                    self.expr(b, bound);
                }
                self.expr(elem_zero, bound);
            }
            Expr::MakeChan { cap, elem_ty } => {
                *elem_ty = self.qual_type(elem_ty);
                if let Some(c) = cap {
                    self.expr(c, bound);
                }
            }
            Expr::Recv { chan } => self.expr(chan, bound),
            Expr::FuncLit {
                params,
                results,
                result_names,
                body,
                ..
            } => {
                for r in results {
                    *r = self.qual_type(r);
                }
                let mut inner = bound.clone();
                inner.extend(result_names.iter().cloned());
                for p in params {
                    p.ty = self.qual_type(&p.ty);
                    inner.insert(p.name.clone());
                }
                self.stmts(body, &mut inner);
            }
            Expr::Int(_) | Expr::Rune(_) | Expr::Float(..) | Expr::Str(_) | Expr::Bool(_) => {}
        }
    }
}

/// Locate a package's source: the standard library vendored into the
/// binary, then `~/.go-rs/src/<path>`, then `$GOROOT/src/<path>`.
///
/// The vendored copy comes first because it is the one this binary was built
/// and tested against. A copy `go install-std` wrote to `~/.go-rs/src` is a
/// snapshot of some *earlier* binary's vendored source, and letting it win
/// meant an upgrade kept running the stale package — `errors.Is` stayed
/// undefined after the binary gained it.
fn resolve_source(path: &str) -> Option<String> {
    // 1. The stdlib vendored into the binary.
    if let Some(src) = vendored_source(path) {
        return Some(src);
    }
    // 2. A package under `~/.go-rs/src/<path>`.
    if let Some(home) = gors_home() {
        let dir = home.join("src").join(path);
        if let Some(src) = read_package_dir(&dir) {
            return Some(src);
        }
    }
    // 3. A local Go toolchain's `$GOROOT/src/<path>` (development fallback).
    let goroot = std::env::var("GOROOT").ok().or_else(goroot_from_go)?;
    let dir = std::path::Path::new(&goroot).join("src").join(path);
    read_package_dir(&dir)
}

/// go-rs's home directory: `$GO_RS_HOME`, else `~/.go-rs`.
pub fn gors_home() -> Option<std::path::PathBuf> {
    if let Ok(h) = std::env::var("GO_RS_HOME") {
        return Some(std::path::PathBuf::from(h));
    }
    std::env::var("HOME")
        .ok()
        .map(|h| std::path::PathBuf::from(h).join(".go-rs"))
}

/// Install the vendored standard library into `~/.go-rs/src/` — every package
/// in [`crate::stdlib_vendor::PACKAGES`], each as `<path>/<name>.go`. Returns
/// the number of packages written.
pub fn install_stdlib() -> Result<usize, String> {
    let home = gors_home().ok_or("go-rs: cannot determine home directory")?;
    let mut n = 0;
    for &(path, src) in crate::stdlib_vendor::PACKAGES {
        let dir = home.join("src").join(path);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("go-rs: cannot create {}: {e}", dir.display()))?;
        let leaf = path.rsplit('/').next().unwrap_or(path);
        let file = dir.join(format!("{leaf}.go"));
        std::fs::write(&file, src)
            .map_err(|e| format!("go-rs: cannot write {}: {e}", file.display()))?;
        n += 1;
    }
    Ok(n)
}

/// Concatenate the non-test, platform-neutral `.go` files of a package directory.
fn read_package_dir(dir: &std::path::Path) -> Option<String> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_buildable_go_file(p))
        .collect();
    files.sort();
    if files.is_empty() {
        return None;
    }
    // Split each file into its import specs and its remaining body; the package is
    // then re-emitted as one clause + one deduplicated import block + all bodies.
    let mut imports: Vec<String> = Vec::new();
    let mut bodies = String::new();
    for f in files {
        if let Ok(text) = std::fs::read_to_string(&f) {
            let (imps, body) = split_file(&text);
            for i in imps {
                if !imports.contains(&i) {
                    imports.push(i);
                }
            }
            bodies.push_str(&body);
            bodies.push('\n');
        }
    }
    let mut out = String::from("package pkg\n");
    for i in &imports {
        out.push_str(&format!("import {i}\n"));
    }
    out.push_str(&bodies);
    Some(out)
}

/// Whether a file is a `.go` source we should compile: not a test, not
/// platform/arch-specific for a platform other than the host.
fn is_buildable_go_file(p: &std::path::Path) -> bool {
    let name = match p.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return false,
    };
    if !name.ends_with(".go") || name.ends_with("_test.go") {
        return false;
    }
    // `foo_linux.go` / `foo_amd64.go` — accept only host-matching suffixes.
    let stem = &name[..name.len() - 3];
    let host_os = std::env::consts::OS;
    let host_arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        a => a,
    };
    for seg in stem.split('_').skip(1) {
        if is_known_os(seg) && seg != host_os && !(seg == "darwin" && host_os == "macos") {
            return false;
        }
        if is_known_arch(seg) && seg != host_arch {
            return false;
        }
    }
    match std::fs::read_to_string(p) {
        Ok(text) => header_constraints_hold(&text),
        Err(_) => true,
    }
}

/// Whether the build constraints in a file's header admit it to this build.
/// A `//go:build` line decides alone when present; otherwise every legacy
/// `// +build` line must hold. `ignore` names no tag of this build, which is
/// what keeps generator files out (`math/bits/make_examples.go`), and so does
/// `race` — the pair `internal/race/{race,norace}.go` both declare `Enabled`,
/// and taking both made the package's constants disagree with themselves.
fn header_constraints_hold(text: &str) -> bool {
    let mut plus_build = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if !l.is_empty() && !l.starts_with("//") {
            break; // past the header; build constraints only appear above it
        }
        if let Some(expr) = l.strip_prefix("//go:build") {
            return build_expr_holds(expr);
        }
        if let Some(expr) = l.strip_prefix("// +build") {
            plus_build.push(expr.to_string());
        }
    }
    plus_build.iter().all(|line| {
        // `// +build a,b !c` — space-separated options OR, comma-joined terms AND.
        line.split_whitespace().any(|opt| {
            opt.split(',').all(|term| match term.strip_prefix('!') {
                Some(t) => !build_tag_holds(t),
                None => build_tag_holds(term),
            })
        })
    })
}

/// Evaluate a `//go:build` expression (`linux && (arm64 || amd64)`, `!race`)
/// the way `go/build/constraint` does: `||` binds loosest, then `&&`, then
/// `!`, with parentheses. A malformed expression holds for nothing.
fn build_expr_holds(expr: &str) -> bool {
    let mut toks = Vec::new();
    let mut rest = expr.trim();
    while !rest.is_empty() {
        let (tok, n) = if rest.starts_with("&&") || rest.starts_with("||") {
            (&rest[..2], 2)
        } else if rest.starts_with(['!', '(', ')']) {
            (&rest[..1], 1)
        } else {
            let n = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                .unwrap_or(rest.len());
            if n == 0 {
                return false;
            }
            (&rest[..n], n)
        };
        toks.push(tok);
        rest = rest[n..].trim_start();
    }
    fn or(t: &[&str], i: &mut usize) -> Option<bool> {
        let mut v = and(t, i)?;
        while t.get(*i) == Some(&"||") {
            *i += 1;
            v |= and(t, i)?;
        }
        Some(v)
    }
    fn and(t: &[&str], i: &mut usize) -> Option<bool> {
        let mut v = not(t, i)?;
        while t.get(*i) == Some(&"&&") {
            *i += 1;
            v &= not(t, i)?;
        }
        Some(v)
    }
    fn not(t: &[&str], i: &mut usize) -> Option<bool> {
        let tok = *t.get(*i)?;
        *i += 1;
        match tok {
            "!" => not(t, i).map(|v| !v),
            "(" => {
                let v = or(t, i)?;
                if t.get(*i) != Some(&")") {
                    return None;
                }
                *i += 1;
                Some(v)
            }
            "&&" | "||" | ")" => None,
            tag => Some(build_tag_holds(tag)),
        }
    }
    let mut i = 0;
    or(&toks, &mut i)
        .filter(|_| i == toks.len())
        .unwrap_or(false)
}

/// Whether one build tag is satisfied: the host `GOOS`/`GOARCH` (with `unix`
/// for a Unix-like `GOOS`, as `go/build` defines it), the `gc` toolchain the
/// stdlib is written for, and the release tags `go1.1` … up to the language
/// level go-rs reports. `cgo`, `race` and every `goexperiment.*` are off,
/// matching `CGO_ENABLED="0"` in `go env`.
fn build_tag_holds(tag: &str) -> bool {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        o => o,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        a => a,
    };
    const UNIX: &[&str] = &[
        "aix",
        "android",
        "darwin",
        "dragonfly",
        "freebsd",
        "hurd",
        "illumos",
        "ios",
        "linux",
        "netbsd",
        "openbsd",
        "solaris",
    ];
    if let Some(minor) = tag.strip_prefix("go1.") {
        let level = crate::banner::GO_COMPAT_VERSION
            .strip_prefix("1.")
            .and_then(|m| m.parse::<u32>().ok());
        return matches!((minor.parse::<u32>(), level), (Ok(m), Some(l)) if m <= l);
    }
    tag == os || tag == arch || tag == "gc" || (tag == "unix" && UNIX.contains(&os))
}

fn is_known_os(s: &str) -> bool {
    matches!(
        s,
        "linux"
            | "darwin"
            | "windows"
            | "freebsd"
            | "netbsd"
            | "openbsd"
            | "js"
            | "wasip1"
            | "plan9"
    )
}

fn is_known_arch(s: &str) -> bool {
    matches!(
        s,
        "amd64"
            | "arm64"
            | "386"
            | "arm"
            | "wasm"
            | "riscv64"
            | "ppc64"
            | "ppc64le"
            | "s390x"
            | "mips64"
    )
}

/// Split a Go source file into its import specs and the body without the
/// `package` clause or `import` declarations (line-based; relies on the
/// gofmt'd one-declaration-per-line layout of stdlib source).
fn split_file(src: &str) -> (Vec<String>, String) {
    let mut imports = Vec::new();
    let mut body = String::new();
    let mut lines = src.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.starts_with("package ") {
            continue;
        }
        if t == "import (" || t.starts_with("import (") {
            // Grouped import block until the closing `)`.
            for l in lines.by_ref() {
                let lt = l.trim();
                if lt == ")" {
                    break;
                }
                if let Some(p) = import_spec_in(lt) {
                    imports.push(p);
                }
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("import ") {
            if let Some(p) = import_spec_in(rest) {
                imports.push(p);
            }
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    (imports, body)
}

/// The import spec a line holds (`_ "x"`, `alias "x"`, `"x"`), without what
/// follows it.
fn import_spec_in(line: &str) -> Option<String> {
    let start = line.find('"')?;
    let end = line[start + 1..].find('"')? + start + 1;
    Some(line[..=end].trim().to_string())
}

fn goroot_from_go() -> Option<String> {
    let out = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Vendored standard-library source embedded in the binary (populated as
/// packages are verified to run on go-rs).
fn vendored_source(path: &str) -> Option<String> {
    crate::stdlib_vendor::source(path)
}

/// The Go signature of a natively implemented stdlib function, as `go doc`
/// prints it (result names dropped), for the wrapper [`stdlib_func_value`]
/// writes when the function is used as a value rather than called. `None` for
/// a name go-rs does not implement natively.
fn stdlib_func_sig(pkg: &str, func: &str) -> Option<&'static str> {
    Some(match (pkg, func) {
        ("fmt", "Sprint" | "Sprintln") => "(a ...any) string",
        ("fmt", "Sprintf") => "(format string, a ...any) string",
        ("fmt", "Append" | "Appendln") => "(b []byte, a ...any) []byte",
        ("fmt", "Appendf") => "(b []byte, format string, a ...any) []byte",
        ("fmt", "Print" | "Println") => "(a ...any) (int, error)",
        ("fmt", "Printf") => "(format string, a ...any) (int, error)",
        ("strings", "ToUpper" | "ToLower" | "ToTitle" | "TrimSpace" | "Title") => {
            "(s string) string"
        }
        ("strings", "Contains" | "HasPrefix" | "HasSuffix" | "EqualFold" | "ContainsAny") => {
            "(s, t string) bool"
        }
        ("strings", "Split") => "(s, sep string) []string",
        ("strings", "Join") => "(elems []string, sep string) string",
        ("strings", "Repeat") => "(s string, count int) string",
        ("strings", "Index" | "Count" | "LastIndex" | "IndexAny" | "Compare") => {
            "(s, t string) int"
        }
        ("strings", "Replace") => "(s, old, new string, n int) string",
        ("strings", "ReplaceAll") => "(s, old, new string) string",
        ("strings", "Fields") => "(s string) []string",
        ("strings", "TrimPrefix" | "TrimSuffix" | "Trim" | "TrimLeft" | "TrimRight") => {
            "(s, t string) string"
        }
        ("strings", "ContainsRune") => "(s string, r rune) bool",
        ("strings", "IndexRune") => "(s string, r rune) int",
        ("strings", "IndexByte" | "LastIndexByte") => "(s string, c byte) int",
        ("strings", "SplitN") => "(s, sep string, n int) []string",
        ("strings", "Map") => "(mapping func(rune) rune, s string) string",
        ("strings", "IndexFunc" | "LastIndexFunc") => "(s string, f func(rune) bool) int",
        ("strings", "ContainsFunc") => "(s string, f func(rune) bool) bool",
        ("strings", "TrimFunc" | "TrimLeftFunc" | "TrimRightFunc") => {
            "(s string, f func(rune) bool) string"
        }
        ("strings", "FieldsFunc") => "(s string, f func(rune) bool) []string",
        ("sort", "Search") => "(n int, f func(int) bool) int",
        ("sort", "SearchInts") => "(a []int, x int) int",
        ("sort", "SearchStrings") => "(a []string, x string) int",
        ("sort", "SearchFloat64s") => "(a []float64, x float64) int",
        ("sort", "IntsAreSorted") => "(x []int) bool",
        ("sort", "StringsAreSorted") => "(x []string) bool",
        ("sort", "Float64sAreSorted") => "(x []float64) bool",
        ("strconv", "ParseBool") => "(str string) (bool, error)",
        ("strconv", "FormatBool") => "(b bool) string",
        ("strconv", "FormatFloat") => "(f float64, fmt byte, prec, bitSize int) string",
        ("strconv", "QuoteRune") => "(r rune) string",
        ("strconv", "Itoa") => "(i int) string",
        ("strconv", "Atoi") => "(s string) (int, error)",
        ("strconv", "ParseInt") => "(s string, base int, bitSize int) (int64, error)",
        ("strconv", "ParseUint") => "(s string, base int, bitSize int) (uint64, error)",
        ("strconv", "FormatUint") => "(i uint64, base int) string",
        ("strconv", "ParseFloat") => "(s string, bitSize int) (float64, error)",
        ("strconv", "FormatInt") => "(i int64, base int) string",
        ("strconv", "Quote" | "QuoteToASCII" | "QuoteToGraphic") => "(s string) string",
        ("strconv", "QuoteRuneToASCII" | "QuoteRuneToGraphic") => "(r rune) string",
        ("strconv", "CanBackquote") => "(s string) bool",
        ("strconv", "IsPrint" | "IsGraphic") => "(r rune) bool",
        (
            "math",
            "Abs" | "Sqrt" | "Floor" | "Ceil" | "Round" | "Trunc" | "Sin" | "Cos" | "Tan" | "Asin"
            | "Acos" | "Atan" | "Sinh" | "Cosh" | "Tanh" | "Exp" | "Log" | "Log2" | "Log10"
            | "Cbrt",
        ) => "(x float64) float64",
        ("math", "Pow" | "Mod" | "Hypot" | "Max" | "Min" | "Atan2") => "(x, y float64) float64",
        ("math", "Copysign") => "(f, sign float64) float64",
        ("math", "Float64bits") => "(f float64) uint64",
        ("math", "Float64frombits") => "(b uint64) float64",
        ("math", "Float32bits") => "(f float32) uint32",
        ("math", "Float32frombits") => "(b uint32) float32",
        ("math", "Inf") => "(sign int) float64",
        ("math", "NaN") => "() float64",
        ("math", "IsInf") => "(f float64, sign int) bool",
        ("math", "IsNaN") => "(f float64) bool",
        ("math", "Signbit") => "(x float64) bool",
        ("sort", "Ints") => "(x []int)",
        ("sort", "Strings") => "(x []string)",
        ("sort", "Float64s") => "(x []float64)",
        ("os", "Getenv") => "(key string) string",
        ("os", "Exit") => "(code int)",
        _ => return None,
    })
}

/// `pkg.Func` used as a value (`f := strings.ToUpper`, `apply(math.Sqrt, 2)`):
/// a function literal of `pkg.Func`'s own signature that forwards its
/// parameters to the call, so the call is lowered exactly as a direct one is.
/// `None` when `pkg.Func` is not a natively implemented function.
pub fn stdlib_func_value(pkg: &str, func: &str) -> Option<Expr> {
    let sig = stdlib_func_sig(pkg, func)?;
    let (params, results) = split_sig(sig);
    let parsed = crate::parse(&format!("package p\nfunc h{params} {results} {{}}\n")).ok()?;
    let f = parsed.funcs.into_iter().next()?;
    let args: Vec<String> = f
        .params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if f.variadic && i + 1 == f.params.len() {
                format!("{}...", p.name)
            } else {
                p.name.clone()
            }
        })
        .collect();
    let call = format!("{pkg}.{func}({})", args.join(", "));
    let body = if results.is_empty() {
        call
    } else {
        format!("return {call}")
    };
    let src = format!("package p\nfunc h{params} {results} {{\n\t{body}\n}}\n");
    let f = crate::parse(&src).ok()?.funcs.into_iter().next()?;
    Some(Expr::FuncLit {
        params: f.params,
        results: f.results,
        result_names: f.result_names,
        body: f.body,
        variadic: f.variadic,
    })
}

/// Split a signature `(params) results` at the parameter list's closing paren.
fn split_sig(sig: &str) -> (&str, &str) {
    let close = sig.find(')').map_or(sig.len(), |i| i + 1);
    (&sig[..close], sig[close..].trim())
}

#[cfg(test)]
mod tests {
    use super::{build_expr_holds, header_constraints_hold};

    /// The tags of the host this test runs on, spelled as `go/build` spells them.
    fn host() -> (&'static str, &'static str) {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            o => o,
        };
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            a => a,
        };
        (os, arch)
    }

    #[test]
    fn build_expressions_follow_go_build_constraint_precedence() {
        let (os, arch) = host();
        assert!(build_expr_holds("!race"));
        assert!(!build_expr_holds("race"));
        assert!(!build_expr_holds("ignore"));
        assert!(!build_expr_holds("gccgo"));
        assert!(build_expr_holds("gc"));
        assert!(!build_expr_holds("cgo"));
        assert!(!build_expr_holds("goexperiment.regabiargs"));
        assert!(build_expr_holds(&format!("{os} && {arch}")));
        assert!(build_expr_holds(&format!("plan9 || {arch}")));
        // `&&` binds tighter than `||`: `a || (b && c)`.
        assert!(build_expr_holds(&format!("{os} || race && cgo")));
        assert!(!build_expr_holds(&format!("({os} || race) && cgo")));
        assert!(build_expr_holds(&format!("!({os} && race)")));
        assert!(build_expr_holds("go1.18 && !go1.99"));
        // Malformed input admits nothing.
        assert!(!build_expr_holds(&format!("{os} &&")));
        assert!(!build_expr_holds(&format!("({os}")));
    }

    #[test]
    fn go_build_line_decides_and_plus_build_lines_all_hold() {
        // `internal/race` ships `race.go` and `norace.go`, both declaring
        // `Enabled`; only one belongs to a build.
        assert!(header_constraints_hold(
            "// Copyright\n\n//go:build !race\n\npackage race\n"
        ));
        assert!(!header_constraints_hold(
            "//go:build race\n\npackage race\n"
        ));
        assert!(!header_constraints_hold(
            "// +build ignore\n\npackage main\n"
        ));
        let (os, _) = host();
        assert!(header_constraints_hold(&format!(
            "// +build plan9 {os}\n// +build !race\n\npackage p\n"
        )));
        assert!(!header_constraints_hold(&format!(
            "// +build {os},race\n\npackage p\n"
        )));
        // A constraint below the package clause is a comment, not a constraint.
        assert!(header_constraints_hold("package p\n\n//go:build ignore\n"));
        assert!(header_constraints_hold("package p\n"));
    }
}
