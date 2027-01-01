//! go-rs — Go as a fusevm frontend.
//!
//! Pipeline: `lexer` (with Go automatic semicolon insertion) → `parser` builds a
//! Go AST → `compiler` lowers it to a `fusevm::Chunk` → fusevm executes it on
//! the shared three-tier Cranelift JIT, calling back into `host` (the strict
//! numeric hook) for Go's `+` string-concatenation overload and string
//! ordering. There is no bespoke VM and no Go runtime here — execution and
//! codegen live in fusevm, the same engine behind zshrs, strykelang, awkrs,
//! vimlrs, elisprs, rubylang, javars, kotlinrs, and scalars.

pub mod aot_native;
pub mod ast;
pub mod banner;
pub mod cli;
pub mod compiler;
pub mod dap;
pub mod embed;
pub mod escape;
mod gomath;
pub mod host;
pub mod instances;
mod isprint;
pub mod lexer;
pub mod lsp;
pub mod parser;
pub mod pkg;
pub mod returns;
pub mod rust_ffi;
pub mod scope;
mod stdio;
pub mod stdlib_vendor;
pub mod tiers;
mod unicase;

pub use banner::version_banner;
pub use embed::run_program;
use fusevm::{Op, Scheduler, VMResult, Value, VM};

/// Parse Go `src` to an AST. Inline `rust { ... }` FFI blocks are desugared to
/// `__rust_compile(...)` statements first (see [`rust_ffi`]), so every parse
/// path — run, `--dump-ast`, `--disasm`, `--dap` — sees the same rewritten
/// source. No-op when the source has no `rust` block.
pub fn parse(src: &str) -> Result<ast::Program, String> {
    let src = rust_ffi::desugar(src);
    parser::parse(&src)
}

/// Parse and lower Go `src` to a runnable fusevm chunk. Imported (non-native)
/// packages are resolved to source, linked in, and compiled together (see
/// [`pkg`]) — the standard library is executed, not reimplemented.
pub fn compile(src: &str) -> Result<fusevm::Chunk, String> {
    let prog = parse(src)?;
    let linked = pkg::link(prog)?;
    compiler::compile(&linked)
}

/// Configure a fresh VM for running go-rs bytecode: install the builtins and the
/// strict numeric hook. Used for the main VM and every goroutine VM.
fn configure_vm(chunk: fusevm::Chunk) -> VM {
    let mut vm = VM::new(chunk);
    host::install(&mut vm);
    vm.set_numeric_hook(std::sync::Arc::new(host::numeric_hook));
    vm
}

/// Run a chunk on a single VM (no goroutines), with the tracing JIT enabled.
fn run_chunk(chunk: fusevm::Chunk) -> Result<Value, String> {
    let mut vm = configure_vm(chunk);
    vm.enable_tracing_jit();
    let result = vm.run();
    // An inline-Rust FFI fault stashes its message and halts the VM; it must be
    // checked on both the `Halted` and `Ok` paths (a fault mid-expression can
    // leave a value on the stack), so surface it before reporting success.
    if let Some(e) = host::take_ffi_error() {
        return Err(e);
    }
    match result {
        VMResult::Ok(v) => Ok(v),
        VMResult::Halted => Ok(vm.stack.last().cloned().unwrap_or(Value::Undef)),
        VMResult::Error(e) => Err(e),
    }
}

/// Run a chunk that uses goroutines/channels under the cooperative scheduler.
/// Every goroutine is its own VM sharing the program and the thread-local heap;
/// the scheduler drives them and services channel operations.
fn run_scheduled(chunk: fusevm::Chunk) -> Result<Value, String> {
    let main_vm = configure_vm(chunk.clone());
    let make_vm = move || configure_vm(chunk.clone());
    // A receive on a closed, drained channel is the one case Go reports as
    // `ok == false`. The scheduler decides it atomically and yields whatever
    // value the frontend nominates, so nominating a unique heap handle (rather
    // than the default `Int(0)`, which a real zero is indistinguishable from)
    // is what makes `v, ok := <-ch` and `for v := range ch` expressible.
    let sched = Scheduler::new(make_vm).with_recv_zero(host::chan_closed_sentinel());
    match sched.run(main_vm) {
        Ok(()) => match host::take_ffi_error() {
            Some(e) => Err(e),
            None => Ok(Value::Undef),
        },
        // Go's runtime reports a deadlock as a fatal error on stderr and exits
        // 2 (`runtime.fatal` -> `exit(2)`), not as a toolchain diagnostic. The
        // goroutine dump Go prints below that line is not reproduced.
        // An embedded run reports it as an error instead.
        Err(fusevm::SchedError::Deadlock) if stdio::embedded() => {
            Err(fusevm::SchedError::Deadlock.to_string())
        }
        Err(fusevm::SchedError::Deadlock) => {
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            eprintln!("{}", fusevm::SchedError::Deadlock);
            std::process::exit(2);
        }
        Err(e) => Err(format!("go-rs: {e}")),
    }
}

/// True if the chunk uses any cooperative-concurrency op (so it must run under
/// the scheduler rather than a single VM).
fn uses_scheduler(chunk: &fusevm::Chunk) -> bool {
    chunk.ops.iter().any(|op| {
        matches!(
            op,
            Op::Go(..)
                | Op::ChanMake
                | Op::ChanSend
                | Op::ChanRecv
                | Op::ChanClose
                | Op::ChanLen
                | Op::ChanCap
                | Op::Select(..)
        )
    })
}

/// Compile and run a Go source string; return the last VM value.
pub fn run_str(src: &str) -> Result<Value, String> {
    let chunk = compile(src)?;
    // A fresh object heap per run — no composite handles leak across programs.
    // Goroutine VMs share this (single-threaded) thread-local heap.
    host::heap_reset();
    if uses_scheduler(&chunk) {
        run_scheduled(chunk)
    } else {
        run_chunk(chunk)
    }
}

/// Read and run a `.go` file.
pub fn run_file(path: &str) -> Result<Value, String> {
    let src =
        std::fs::read_to_string(path).map_err(|e| format!("go-rs: cannot read {path}: {e}"))?;
    run_str(&src)
}

/// Compile `src` and return a human-readable disassembly of the fusevm chunk
/// (for `go --disasm`).
pub fn disassemble(src: &str) -> Result<String, String> {
    Ok(compile(src)?.disassemble())
}

/// `go vet`: parse and compile `src`, returning `Ok(())` if it is well-formed
/// (no lex/parse/compile error) without running it.
pub fn vet(src: &str) -> Result<(), String> {
    compile(src).map(|_| ())
}

/// `go env`: the Go environment as go-rs reports it. A curated, deterministic
/// subset (no `go` toolchain paths — go-rs has no module system).
pub fn env_report() -> String {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    [
        ("GOOS", os.to_string()),
        ("GOARCH", arch.to_string()),
        ("GOVERSION", format!("go{}", banner::GO_COMPAT_VERSION)),
        ("GOENGINE", format!("go-rs {}", env!("CARGO_PKG_VERSION"))),
        ("CGO_ENABLED", "0".to_string()),
        ("GOROOT", String::new()),
        ("GOPATH", String::new()),
    ]
    .iter()
    .map(|(k, v)| format!("{k}=\"{v}\""))
    .collect::<Vec<_>>()
    .join("\n")
        + "\n"
}
