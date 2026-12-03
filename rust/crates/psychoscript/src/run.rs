//! Compiling a program, setting up its heap, built-ins and host globals, and copying its outcome out.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::bytecode::{ModuleSource, Program};
use crate::compiler::{self, CompileError};
use crate::convert;
use crate::host::{self, RunHost};
use crate::link::{Source, Sources};
use crate::nesting;
use crate::object::{Closure, Kind, Obj, SYM_TO_STRING_TAG};
use crate::program::Running;
use crate::runtime::{Module, ProgramOptions, Run};
use crate::strings::Strings;
use crate::value::Value;
use crate::vm::Vm;
use crate::{Data, Diagnostic, DiagnosticKind, HostString, Outcome, Runtime};

/// Native stack that parsing and compiling may use per unit of [`nesting::bound`], measured with
/// `bench/examples/stack_probe.rs`, with headroom. The costliest form per unit is a chain of prefix operators: 819 B a
/// level in release builds and 12.9 KB in debug builds.
pub const COMPILE_STACK_PER_LEVEL: usize = if cfg!(debug_assertions) {
    16 << 10
} else {
    1 << 10
};
/// The native stack a run may use from where it is driven, wherever it runs: past it a call fails with a RangeError, so
/// where a program runs never changes what it can do. A run on the caller's thread assumes this much is free there.
pub const RUN_STACK_BUDGET: usize = 512 << 10;
/// Room on a thread beyond what its work is measured to need.
pub(crate) const THREAD_STACK_BASE: usize = 256 << 10;
/// The most levels, by [`nesting::bound`], a program is parsed with: a deeper one is refused unparsed. The parser
/// has no guard of its own and recurses once a level, so it takes stack, memory and time by a program's depth (1 MiB
/// of `{` took 961 MiB and 0.6 s in a release build), for a program the compiler then refuses past 2,000 levels.
/// The bound counts a level for each token of the longest item at each depth, so this is far above what a program
/// that compiles needs: of 35 minified bundles, up to 1.1 MB, the deepest was bounded at 591.
pub const MAX_COMPILE_LEVELS: usize = 1 << 16;

/// A program compiled once to run many times: its bytecode and the strings it interned, which every run starts from
/// a copy of, so a run of it is the same as a run of its source. Cheap to clone, and shared across threads.
/// Owned source form of a running or compiled program, kept for snapshots.
#[derive(Clone)]
pub(crate) enum CompiledSource {
    Single(Arc<str>),
    Linked { entry: String, sources: Vec<Source> },
}

impl CompiledSource {
    pub(crate) fn entry_code(&self) -> Arc<str> {
        match self {
            CompiledSource::Single(c) => c.clone(),
            CompiledSource::Linked { entry, sources } => sources
                .iter()
                .find(|s| s.name == *entry)
                .map(|s| Arc::from(s.code.as_str()))
                .unwrap_or_else(|| Arc::from("")),
        }
    }
}

#[derive(Clone)]
pub struct Compiled(Arc<CompiledProgram>);

struct CompiledProgram {
    code: Arc<str>,
    source: CompiledSource,
    program: Program,
    atoms: Strings,
}

impl Compiled {
    /// The program's entry source.
    pub fn code(&self) -> &str {
        &self.0.code
    }
}

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compiled")
            .field("bytes", &self.0.code.len())
            .finish()
    }
}

/// Input to [`Runtime::compile`]: a single source string, or named [`Sources`](crate::Sources) linked at compile time.
#[derive(Clone, Copy, Debug)]
pub enum ProgramSource<'a> {
    Single(&'a str),
    Linked(&'a Sources),
}

impl<'a> From<&'a str> for ProgramSource<'a> {
    fn from(code: &'a str) -> Self {
        ProgramSource::Single(code)
    }
}

impl<'a> From<&'a String> for ProgramSource<'a> {
    fn from(code: &'a String) -> Self {
        ProgramSource::Single(code)
    }
}

impl<'a> From<&'a Sources> for ProgramSource<'a> {
    fn from(sources: &'a Sources) -> Self {
        ProgramSource::Linked(sources)
    }
}

/// A program to run: its source, linked sources, or the program [`Runtime::compile`] made of it.
#[derive(Clone, Copy, Debug)]
pub enum Code<'a> {
    Source(&'a str),
    Sources(&'a Sources),
    Compiled(&'a Compiled),
}

impl<'a> From<&'a str> for Code<'a> {
    fn from(code: &'a str) -> Self {
        Code::Source(code)
    }
}

impl<'a> From<&'a String> for Code<'a> {
    fn from(code: &'a String) -> Self {
        Code::Source(code)
    }
}

impl<'a> From<&'a Sources> for Code<'a> {
    fn from(sources: &'a Sources) -> Self {
        Code::Sources(sources)
    }
}

impl<'a> From<&'a Compiled> for Code<'a> {
    fn from(code: &'a Compiled) -> Self {
        Code::Compiled(code)
    }
}

/// A synchronous named module compiled once to be merged and executed in any
/// [`Session`](crate::Session) or [`HostCtx`](crate::HostCtx) without re-parsing or re-compiling.
/// Cheap to clone, immutable, and `Send + Sync`.
#[derive(Clone)]
pub struct CompiledModule(Arc<CompiledModuleInner>);

struct CompiledModuleInner {
    source: Arc<ModuleSource>,
    program: Program,
    atoms: Strings,
}

impl CompiledModule {
    /// The module's name, shown in stack traces (e.g. `"helper.js"`).
    pub fn name(&self) -> &str {
        &self.0.source.name
    }

    /// The module's source text.
    pub fn code(&self) -> &str {
        &self.0.source.code
    }

    pub(crate) fn source_arc(&self) -> Arc<ModuleSource> {
        self.0.source.clone()
    }

    pub(crate) fn parts(&self) -> (&Program, &Strings) {
        (&self.0.program, &self.0.atoms)
    }
}

impl std::fmt::Debug for CompiledModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledModule")
            .field("name", &self.0.source.name)
            .field("bytes", &self.0.source.code.len())
            .finish()
    }
}

/// Parses and compiles a program (single source or linked sources), or the diagnostic a run of it would fail with
/// before running anything.
pub fn compile_input(
    input: ProgramSource<'_>,
    modules: &[(String, Module)],
    max_source_bytes: usize,
) -> Result<Compiled, Diagnostic> {
    let mut atoms = Strings::fresh();
    match input {
        ProgramSource::Single(code) => {
            let program = compile(code, &mut atoms, max_source_bytes)
                .map_err(|e| compile_diagnostic(code, None, e))?;
            let code_arc: Arc<str> = Arc::from(code);
            Ok(Compiled(Arc::new(CompiledProgram {
                code: code_arc.clone(),
                source: CompiledSource::Single(code_arc),
                program,
                atoms,
            })))
        }
        ProgramSource::Linked(sources) => {
            let (program, used) =
                crate::link::compile_linked(sources, modules, &mut atoms, max_source_bytes)?;
            let compiled_source = CompiledSource::Linked {
                entry: sources.entry.clone(),
                sources: used,
            };
            let code_arc = compiled_source.entry_code();
            Ok(Compiled(Arc::new(CompiledProgram {
                code: code_arc,
                source: compiled_source,
                program,
                atoms,
            })))
        }
    }
}

/// Parses and compiles a synchronous named module once, tagging it with `name` for per-module
/// `file:line:col` stack traces and `Function.prototype.toString`.
pub fn compile_module(
    code: &str,
    name: &str,
    max_source_bytes: usize,
) -> Result<CompiledModule, Diagnostic> {
    compile_module_with_budget(code, name, max_source_bytes, RUN_STACK_BUDGET)
        .map_err(|e| compile_diagnostic(code, Some(name), e))
}

/// Compiles a synchronous named module using `budget` bytes of native stack before moving to a
/// helper thread.
pub(crate) fn compile_module_with_budget(
    code: &str,
    name: &str,
    max_source_bytes: usize,
    budget: usize,
) -> Result<CompiledModule, CompileError> {
    let mut atoms = Strings::fresh();
    let program = compile_with_budget(code, &mut atoms, max_source_bytes, budget, true)?;
    let source = Arc::new(ModuleSource {
        name: Arc::from(name),
        code: Arc::from(code),
        host: false,
    });
    Ok(CompiledModule(Arc::new(CompiledModuleInner {
        source,
        program,
        atoms,
    })))
}

pub(crate) fn compile_module_program(
    code: &str,
    atoms: &mut Strings,
    max_source_bytes: usize,
) -> Result<Program, CompileError> {
    compile_with_budget(code, atoms, max_source_bytes, RUN_STACK_BUDGET, true)
}

fn compile_diagnostic(code: &str, name: Option<&str>, e: CompileError) -> Diagnostic {
    let location = e.offset.map(|o| line_col(code, o));
    let message = format!(
        "{}{}",
        e.message,
        frame_line_for(name.unwrap_or("<program>"), location)
    );
    let suggestions = if e.kind == DiagnosticKind::UnsupportedSyntax {
        vec![crate::compiler::SUPPORTED_SYNTAX.into()]
    } else {
        Vec::new()
    };
    Diagnostic {
        kind: e.kind,
        message: message.into(),
        module: None,
        location,
        suggestions,
    }
}

pub fn execute(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> Outcome {
    let run = AssertUnwindSafe(|| settled(rt.program(code, options).run()));
    std::panic::catch_unwind(run).unwrap_or_else(|_| internal_error())
}

/// Compiles on the caller's thread when the program's syntax is shallow enough to compile within the run's stack
/// budget, whatever its length; a deeper one compiles on a thread with the stack its nesting needs. Running needs no
/// more native stack for deep syntax, so only compiling moves. On `wasm32`, where spawning a helper thread is
/// unsupported, programs exceeding `RUN_STACK_BUDGET` return an error instead of attempting to spawn or overflowing
/// the wasm stack.
/// Minimum free native stack required to compile inline when nested inside a running VM.
const COMPILE_NESTED_BASE: usize = 64 << 10;

pub fn compile(
    code: &str,
    atoms: &mut Strings,
    max_source_bytes: usize,
) -> Result<Program, CompileError> {
    compile_with_budget(code, atoms, max_source_bytes, RUN_STACK_BUDGET, false)
}

fn compile_with_budget(
    code: &str,
    atoms: &mut Strings,
    max_source_bytes: usize,
    budget: usize,
    sync_module: bool,
) -> Result<Program, CompileError> {
    if code.len() > max_source_bytes {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: format!("Program is larger than {max_source_bytes} bytes."),
            offset: None,
        });
    }
    let run_compile = |code: &str, atoms: &mut Strings| {
        if sync_module {
            compiler::compile_module(code, atoms)
        } else {
            compiler::compile(code, atoms)
        }
    };
    let headroom = if budget < RUN_STACK_BUDGET {
        COMPILE_NESTED_BASE
    } else {
        0
    };
    let inline_budget = budget.saturating_sub(headroom);
    // A program nests no deeper than it has bytes, so a short one needs no scan to know it fits.
    let fits = |levels: usize| levels.saturating_mul(COMPILE_STACK_PER_LEVEL) <= inline_budget;
    let need = match fits(code.len()) {
        true => 0,
        false => nesting::bound(code).saturating_mul(COMPILE_STACK_PER_LEVEL),
    };
    if budget >= headroom && need <= inline_budget {
        return run_compile(code, atoms);
    }
    if need > MAX_COMPILE_LEVELS.saturating_mul(COMPILE_STACK_PER_LEVEL) {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: "SyntaxError: Program is nested too deeply to compile.".into(),
            offset: None,
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(CompileError {
            kind: DiagnosticKind::ExecutionFailure,
            message: "The program is nested too deeply to compile: no thread with enough stack."
                .into(),
            offset: None,
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let stack_size = need.max(RUN_STACK_BUDGET).saturating_add(THREAD_STACK_BASE);
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(stack_size)
                .spawn_scoped(s, || run_compile(code, atoms))
                .map_err(|_| CompileError {
                    kind: DiagnosticKind::ExecutionFailure,
                    message:
                        "The program is nested too deeply to compile: no thread with enough stack."
                            .into(),
                    offset: None,
                })?
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

/// Runs a compile of sources nested no deeper than `levels` (at most `MAX_COMPILE_LEVELS`): on the caller's thread
/// when that fits in the run's stack budget, else on a thread with the stack it needs.
pub(crate) fn on_compile_stack<T: Send>(
    levels: usize,
    compile: impl FnOnce() -> T + Send,
) -> Result<T, CompileError> {
    let need = levels.saturating_mul(COMPILE_STACK_PER_LEVEL);
    if need <= RUN_STACK_BUDGET {
        return Ok(compile());
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = compile;
        Err(CompileError {
            kind: DiagnosticKind::ExecutionFailure,
            message: "The program is nested too deeply to compile: no thread with enough stack."
                .into(),
            offset: None,
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::scope(|s| {
            let thread = std::thread::Builder::new()
                .stack_size(need.saturating_add(THREAD_STACK_BASE))
                .spawn_scoped(s, compile)
                .map_err(|_| CompileError {
                    kind: DiagnosticKind::ExecutionFailure,
                    message:
                        "The program is nested too deeply to compile: no thread with enough stack."
                            .into(),
                    offset: None,
                })?;
            Ok(thread
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        })
    }
}
/// The outcome of a run, or for an interrupted one, an `ExecutionFailure` that says so.
fn settled(run: Result<Outcome, crate::Interrupted>) -> Outcome {
    run.unwrap_or_else(|i| failed(diagnostic(DiagnosticKind::ExecutionFailure, i.to_string())))
}

/// A defect in the interpreter, reported instead of unwinding into the host.
fn internal_error() -> Outcome {
    failed(Diagnostic {
        kind: DiagnosticKind::ExecutionFailure,
        message: "Internal interpreter error.".into(),
        module: None,
        location: None,
        suggestions: Vec::new(),
    })
}

fn failed(error: Diagnostic) -> Outcome {
    Outcome {
        result: Err(error),
        warnings: Vec::new(),
        logs: Vec::new(),
        truncated: false,
        metadata: Data::Null,
    }
}

/// Compiles a program and sets up its run, or the outcome when it does not compile.
pub fn start(
    rt: &Runtime,
    code: Code<'_>,
    options: &ProgramOptions,
) -> Result<Box<Running>, Box<Outcome>> {
    let setup = rt.setup();
    let (code, compiled_source, mut program, atoms) = match code {
        Code::Compiled(c) => (
            c.0.code.clone(),
            c.0.source.clone(),
            c.0.program.clone(),
            c.0.atoms.clone(),
        ),
        Code::Source(code) => {
            let mut atoms = Strings::fresh();
            match compile(code, &mut atoms, rt.setup().limits.source_limit()) {
                Ok(p) => {
                    let arc: Arc<str> = Arc::from(code);
                    (arc.clone(), CompiledSource::Single(arc), p, atoms)
                }
                Err(e) => return Err(Box::new(failed(compile_diagnostic(code, None, e)))),
            }
        }
        Code::Sources(sources) => {
            let mut atoms = Strings::fresh();
            match crate::link::compile_linked(
                sources,
                &setup.modules,
                &mut atoms,
                setup.limits.source_limit(),
            ) {
                Ok((p, used)) => {
                    let cs = CompiledSource::Linked {
                        entry: sources.entry.clone(),
                        sources: used,
                    };
                    (cs.entry_code(), cs, p, atoms)
                }
                Err(e) => return Err(Box::new(failed(e))),
            }
        }
    };
    let run = Run::new(options.run_id.clone(), Data::Null);
    let globals = setup.globals_for(&run);
    let internal_globals = setup.internal_globals_for(&run);
    let host = RunHost::new(
        globals,
        internal_globals,
        setup.modules.clone(),
        setup.translate,
        run,
    );
    let mut vm = Vm::new(host, setup.limits, atoms);
    vm.start_cpu_meter();
    vm.setup();
    crate::builtins::ensure_program(&mut vm, &program);
    host::install(
        &mut vm,
        &program.globals,
        program.sources.iter().any(|s| s.host),
    );
    vm.load_bigints(&mut program);
    vm.snapshot_base = crate::snapshot::Base::of(&vm);
    vm.start_heap_meter(false, setup.measure_heap);
    for (k, v) in &options.bindings {
        // Host globals of the same name win, as in the reference.
        if k.as_str().is_some_and(|k| host::has_host_global(&vm, k)) {
            continue;
        }
        let val = convert::from_data(&mut vm, v);
        let a = vm.atoms.intern(&k.to_run_text());
        vm.global_map.insert(a, val);
    }
    vm.code = code.clone();
    vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
    vm.locale = setup.locale.clone();
    vm.load(program);
    Ok(Box::new(Running::new(vm, compiled_source)))
}

/// A fresh run for a saved program: compiled and set up with the saved limits and no bindings, ready to be filled in.
pub struct Resumed {
    pub running: Box<Running>,
    pub bytecode: String,
}

pub fn start_for_resume(
    rt: &Runtime,
    restored: crate::snapshot::Restored,
) -> Result<Resumed, crate::snapshot::SnapshotError> {
    let setup = rt.setup();
    let mut atoms = Strings::fresh();
    let (code, compiled_source, mut program) = match restored.source {
        // The run that saved the state accepted its sources: they compile again whatever their size.
        crate::snapshot::RestoredSource::Single(code) => {
            let program = compile(&code, &mut atoms, code.len()).map_err(|_| {
                crate::snapshot::SnapshotError::new(
                    "Source main does not compile in this build, so it can't resume.",
                )
            })?;
            let arc: Arc<str> = Arc::from(code);
            (arc.clone(), CompiledSource::Single(arc), program)
        }
        crate::snapshot::RestoredSource::Linked { entry, sources } => {
            let input = Sources {
                entry: entry.clone(),
                sources,
            };
            let (program, used) =
                crate::link::compile_linked(&input, &setup.modules, &mut atoms, usize::MAX)
                    .map_err(|e| {
                        crate::snapshot::SnapshotError::new(format!(
                            "A saved module no longer compiles in this build: {}",
                            e.message_lossy()
                        ))
                    })?;
            let cs = CompiledSource::Linked {
                entry,
                sources: used,
            };
            (cs.entry_code(), cs, program)
        }
    };
    let bytecode = crate::snapshot::bytecode_hash(&program);
    let run = Run::new(restored.run_id, restored.metadata);
    let globals = setup.globals_for(&run);
    let internal_globals = setup.internal_globals_for(&run);
    if crate::snapshot::hosts_id(&globals, &internal_globals) != restored.hosts {
        return Err(crate::snapshot::SnapshotError::new(
            "This state was saved by a runtime with other host globals; resume it with the same ones.",
        ));
    }
    let host = RunHost::new(
        globals,
        internal_globals,
        setup.modules.clone(),
        setup.translate,
        run,
    );
    let mut vm = Vm::new(host, restored.limits, atoms);
    vm.start_cpu_meter();
    vm.setup();
    crate::builtins::ensure_program(&mut vm, &program);
    host::install(
        &mut vm,
        &program.globals,
        program.sources.iter().any(|s| s.host),
    );
    vm.load_bigints(&mut program);
    vm.snapshot_base = crate::snapshot::Base::of(&vm);
    vm.start_heap_meter(true, setup.measure_heap);
    vm.code = code.clone();
    vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
    vm.locale = setup.locale.clone();
    vm.load(program);
    Ok(Resumed {
        running: Box::new(Running::new(vm, compiled_source)),
        bytecode,
    })
}

/// The outcome reported for an interrupted run, to a suspend that asks after it.
pub fn failed_interrupted() -> Outcome {
    failed(diagnostic(
        DiagnosticKind::ExecutionFailure,
        crate::Interrupted.to_string(),
    ))
}

/// What `Program::run` reports for a run a suspender stopped.
pub fn failed_suspended() -> Outcome {
    failed(diagnostic(
        DiagnosticKind::ExecutionFailure,
        "The run was suspended; run it with run_resumable to get its state.".into(),
    ))
}

/// Runs the program's body to its first suspension.
pub fn call_main(vm: &mut Vm) {
    let proto = vm.protos[0].clone();
    let fp = vm.realm.function_proto;
    let main = Value::Obj(vm.alloc(Obj::new(
        Some(fp),
        Kind::Closure(Box::new(Closure {
            proto,
            upvals: Arc::from(Vec::new()),
            this: Value::Undef,
            home: Value::Undef,
            fields: Value::Undef,
        })),
    )));
    let args: Vec<Value> = if vm.module_count > 0 {
        let count = vm.module_count as usize;
        let tag = vm.static_str("Module");
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let ns = vm.alloc(Obj::new(None, Kind::Ordinary));
            vm.heap[ns as usize]
                .props
                .push_new(SYM_TO_STRING_TAG, tag, 0);
            items.push(Value::Obj(ns));
        }
        let ap = vm.realm.array_proto;
        let arr = vm.alloc(Obj::new(Some(ap), Kind::Array(items)));
        vec![Value::Obj(arr)]
    } else {
        Vec::new()
    };
    vm.resumable_run = true;
    vm.start_handover_fuel();
    let r = vm.call(&main, Value::Undef, &args);
    vm.resumable_run = false;
    if let Err(e) = r
        && vm.outcome.is_none()
    {
        vm.outcome = Some(Err(e));
    }
}

/// The outcome of a run that ended: host work it left running is interrupted, then the result is copied out.
pub fn finish(r: Running) -> Outcome {
    let Running { mut vm, .. } = r;
    vm.host.tasks.clear();
    outcome(&mut vm)
}

/// The outcome of the run's program, or of a session's call, copied out of the VM: its result, warnings and logs.
pub fn outcome(vm: &mut Vm) -> Outcome {
    if vm.outcome.is_some() {
        vm.heap_final();
    }
    let result = match (vm.fatal.clone(), vm.outcome.take()) {
        (Some(f), _) => Err(fatal_diagnostic(&f)),
        (None, Some(Ok(v))) => match vm.result_json.take() {
            Some(j) => Ok(Data::from_run_json(j)),
            None => match convert::to_json(vm, &v) {
                Ok(j) => Ok(Data::from_run_json(j)),
                Err(e) => Err(diagnose(vm, &e)),
            },
        },
        (None, Some(Err(e))) => Err(diagnose(vm, &e)),
        (None, None) => Err(diagnostic(
            DiagnosticKind::ExecutionFailure,
            "The program did not finish.".into(),
        )),
    };
    let result = match (vm.fatal.clone(), result) {
        (Some(f), Ok(_)) => Err(fatal_diagnostic(&f)),
        (_, r) => r,
    };
    let warnings = if result.is_ok() {
        warnings(vm)
    } else {
        Vec::new()
    };
    let logs = std::mem::take(&mut vm.logs)
        .iter()
        .map(|l| HostString::from_run_text(l))
        .collect();
    let metadata = vm.host.run.metadata();
    bound_output(
        Outcome {
            result,
            warnings,
            logs,
            truncated: false,
            metadata,
        },
        vm.limits.max_output_bytes,
    )
}

/// Rejections nothing handled, in promise creation order, once completed host calls have settled their promises.
fn warnings(vm: &mut Vm) -> Vec<Diagnostic> {
    while let Some((p, s)) = vm.inbox.pop_front() {
        if !matches!(s, host::Settlement::Interrupted) {
            host::settle(vm, p, s);
        }
    }
    let mut unhandled = std::mem::take(&mut vm.host.unhandled);
    unhandled.sort_by_key(|(p, _)| *p);
    unhandled
        .into_iter()
        .map(|(p, reason)| {
            // Where its reason was thrown, as the promise keeps it.
            vm.thrown = match &vm.heap[p as usize].kind {
                Kind::Promise(d) => d.thrown.as_ref().map(|t| Box::new((reason, (**t).clone()))),
                _ => None,
            };
            diagnose_with(
                vm,
                &reason,
                "Unhandled rejection from an un-awaited promise: ",
            )
        })
        .collect()
}

/// The JSON text a diagnostic crosses the reference's boundary as, for the output budget.
fn diagnostic_json(d: &Diagnostic) -> String {
    let mut fields = vec![
        (HostString::from("kind"), Data::String(d.kind.name().into())),
        (HostString::from("message"), Data::String(d.message.clone())),
    ];
    if let Some((line, column)) = d.location {
        let loc = match &d.module {
            Some(m) => serde_json::json!({ "module": m, "line": line, "column": column }),
            None => serde_json::json!({ "line": line, "column": column }),
        };
        fields.push(("location".into(), Data::from(loc)));
    }
    if !d.suggestions.is_empty() {
        fields.push((
            "suggestions".into(),
            Data::Array(d.suggestions.iter().cloned().map(Data::String).collect()),
        ));
    }
    Data::Object(fields).to_json_string()
}

/// A diagnostic whose message is a run's text (see `strings`), which keeps unpaired surrogates.
pub(crate) fn diagnostic(kind: DiagnosticKind, message: String) -> Diagnostic {
    Diagnostic {
        kind,
        message: HostString::from_run_text(&message),
        module: None,
        location: None,
        suggestions: Vec::new(),
    }
}

/// A diagnostic for an uncatchable stop (timeout, slice, heap cap, or interruption): its message followed by the
/// program's stack where it stopped, and its location at the innermost frame, matching `diagnose_text`.
pub(crate) fn fatal_diagnostic(f: &crate::vm::Fatal) -> Diagnostic {
    let trace = f.stack.as_deref().unwrap_or("");
    Diagnostic {
        kind: f.kind.clone(),
        message: HostString::from_run_text(&format!("{}{trace}", f.message)),
        module: f.module.clone(),
        location: f.location,
        suggestions: Vec::new(),
    }
}

/// The diagnostic for an uncaught value.
fn diagnose(vm: &mut Vm, e: &Value) -> Diagnostic {
    diagnose_with(vm, e, "")
}

/// The diagnostic for an uncaught value, its message after `prefix`.
fn diagnose_with(vm: &mut Vm, e: &Value, prefix: &str) -> Diagnostic {
    let (kind, message, module, location, suggestions) = diagnose_text(vm, e);
    Diagnostic {
        kind,
        message: HostString::from_run_text(&format!("{prefix}{message}")),
        module,
        location,
        suggestions,
    }
}

/// An uncaught value's kind, message as a run's text, module, location and suggestions.
type Diagnosed = (
    DiagnosticKind,
    String,
    Option<String>,
    Option<(u32, u32)>,
    Vec<HostString>,
);

/// The reference's `normalizeError`: the message is what Node prints for an uncaught error, `name: message` and the
/// program's stack where it was thrown, or for a value that is not an Error, `Uncaught <value>` and the stack of the
/// throw. The location is the stack's innermost frame.
fn diagnose_text(vm: &mut Vm, e: &Value) -> Diagnosed {
    // Where the run first saw it thrown, when it is the value the run last threw.
    let thrown = match vm.thrown.as_deref() {
        Some((v, t)) if crate::stack::same_value(v, e) => t.clone(),
        _ => crate::object::Thrown::default(),
    };
    if let Value::Obj(id) = e
        && let Kind::Error(failure) = &vm.heap[*id as usize].kind
    {
        let id = *id;
        if let Some(f) = failure.clone() {
            let (module, location) = match f.offset {
                Some(o) => (
                    vm.source_name(f.source).map(str::to_owned),
                    Some(line_col(vm.source_code(f.source), o)),
                ),
                None => (None, None),
            };
            let trace = f.trace.clone().unwrap_or_else(|| {
                frame_line_for(module.as_deref().unwrap_or("<program>"), location)
            });
            let message = match f.kind {
                // A host's failure reads as an Error of its message, whatever its kind.
                _ if f.host && f.message.is_empty() => format!("Error{trace}"),
                _ if f.host => format!("Error: {}{trace}", f.message),
                DiagnosticKind::ExecutionFailure
                | DiagnosticKind::InvalidDataValue
                | DiagnosticKind::UnsupportedSyntax => {
                    let (name, _) = convert::error_parts(vm, id);
                    format!("{name}: {}{trace}", f.message)
                }
                _ => f.message.clone(),
            };
            let suggestions = vm.host.suggestions.get(&id).cloned().unwrap_or_default();
            return (f.kind, message, module, location, suggestions);
        }
        let sk = vm.names.stack;
        // Read as display reads it: its header formatted if not yet, a program getter not run.
        let pending = vm.heap[id as usize]
            .props
            .prop(sk)
            .is_some_and(|p| p.flags & crate::object::PENDING_STACK != 0);
        let stack = match pending {
            true => vm.fix_stack(id, sk),
            false => vm.peek(id, sk),
        };
        let text = match stack {
            Value::Str(s) if !vm.text(s).is_empty() => vm.text(s).to_owned(),
            _ => convert::error_to_string(vm, id),
        };
        // A `stack` the program replaced with text naming no frame still says where the error was thrown.
        return match first_frame(&text, vm.module_sources()) {
            Some((module, location)) => (
                DiagnosticKind::ExecutionFailure,
                text,
                module,
                location,
                Vec::new(),
            ),
            None => {
                let (module, location) = match thrown.offset {
                    Some(o) => (
                        vm.source_name(thrown.source).map(str::to_owned),
                        Some(line_col(vm.source_code(thrown.source), o)),
                    ),
                    None => (None, None),
                };
                let message = format!(
                    "{text}{}",
                    frame_line_for(module.as_deref().unwrap_or("<program>"), location)
                );
                (
                    DiagnosticKind::ExecutionFailure,
                    message,
                    module,
                    location,
                    Vec::new(),
                )
            }
        };
    }
    // As the reference does, a thrown value's internals never show through a failure.
    let text = if convert::holds_runtime_reference(vm, e) {
        "a non-data value".to_owned()
    } else {
        let text = convert::format_value(vm, e);
        // Past the string limit the reference's failure is the RangeError its formatting threw.
        if convert::text_too_long(&text) {
            return (
                DiagnosticKind::ExecutionFailure,
                "RangeError: Invalid string length".to_owned(),
                None,
                None,
                Vec::new(),
            );
        }
        text
    };
    let (module, location) = match thrown.offset {
        Some(o) => (
            vm.source_name(thrown.source).map(str::to_owned),
            Some(line_col(vm.source_code(thrown.source), o)),
        ),
        None => (None, None),
    };
    let trace = thrown
        .trace
        .unwrap_or_else(|| frame_line_for(module.as_deref().unwrap_or("<program>"), location));
    (
        DiagnosticKind::ExecutionFailure,
        format!("Uncaught {text}{trace}"),
        module,
        location,
        Vec::new(),
    )
}

/// The `    at <file>:line:col` line a location stands for; none without one.
fn frame_line_for(file: &str, location: Option<(u32, u32)>) -> String {
    match location {
        Some((line, col)) => format!("\n    at {file}:{line}:{col}"),
        None => String::new(),
    }
}

/// The module a stack line names (`None` for the program) and its line and column.
type FrameLocation = (Option<String>, Option<(u32, u32)>);

/// The first `stack` line of `text` naming a program or loaded module place,
/// `    at [name (]<file>:line:col[)]`: `Some` with its line and column when it names a real one,
/// `Some(None)` when its numbers name none, `None` when there is no such line; with the module's name when it
/// names a module's.
fn first_frame(text: &str, modules: &[Arc<ModuleSource>]) -> Option<FrameLocation> {
    fn match_file<'a>(rest: &'a str, file: &str) -> Option<(&'a str, &'a str)> {
        let after = if let Some(after) = rest.strip_prefix(file) {
            after
        } else {
            let at = rest.rfind(file)?;
            if at == 0 || !rest[..at].ends_with(" (") {
                return None;
            }
            &rest[at + file.len()..]
        };
        after.strip_prefix(':')?.split_once(':')
    }
    text.split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let rest = line.strip_prefix("    at ")?;
            let rest = rest.strip_suffix(')').unwrap_or(rest);
            let rest = rest.strip_prefix("async ").unwrap_or(rest);
            let (module, (l, c)) = match match_file(rest, "<program>") {
                Some(at) => (None, at),
                None => modules
                    .iter()
                    .find_map(|m| Some((Some(m.name.to_string()), match_file(rest, &m.name)?)))?,
            };
            let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
            if !digits(l) || !digits(c) {
                return None;
            }
            Some(match (l.parse::<u32>(), c.parse::<u32>()) {
                (Ok(l), Ok(c)) if l >= 1 && c >= 1 => (module, Some((l, c))),
                _ => (None, None),
            })
        })
}

/// The byte offsets `[start, end)` of 1-based lines `first` to `last` (inclusive) of `code`.
fn program_range(code: &str, (first, last): (u32, u32)) -> (u32, u32) {
    let start_of = |line: u32| -> usize {
        if line <= 1 {
            return 0;
        }
        code.match_indices('\n')
            .nth(line as usize - 2)
            .map_or(code.len(), |(i, _)| i + 1)
    };
    (
        start_of(first) as u32,
        start_of(last.saturating_add(1)) as u32,
    )
}

/// 1-based line and column (in UTF-16 units) of a byte offset.
pub(crate) fn line_col(code: &str, offset: u32) -> (u32, u32) {
    let offset = (offset as usize).min(code.len());
    let before = code.get(..offset).unwrap_or(code);
    let line = before.matches('\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].encode_utf16().count() as u32 + 1;
    (line, col)
}

/// Keeps the result and logs within `max_output_bytes`, the way the reference does.
fn bound_output(mut outcome: Outcome, max: Option<usize>) -> Outcome {
    let Some(max) = max else { return outcome };
    let mut value_bytes = 0;
    if let Ok(v) = &outcome.result {
        let text = v.to_json_string();
        value_bytes = text.len();
        if value_bytes > max {
            let mut cut = max;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            outcome.result = Ok(Data::String(HostString::from(format!(
                "{} [result truncated: {value_bytes} bytes exceeds the {max}-byte output limit; return a smaller value]",
                &text[..cut]
            ))));
            outcome.truncated = true;
        }
    }
    // Warnings have a budget of their own, so result data cannot starve them.
    let mut used = 0;
    let fit = outcome
        .warnings
        .iter()
        .take_while(|w| {
            used += diagnostic_json(w).len() + 1;
            used <= max
        })
        .count();
    if fit < outcome.warnings.len() {
        let omitted = outcome.warnings.len() - fit;
        outcome.warnings.truncate(fit);
        outcome.warnings.push(diagnostic(
            DiagnosticKind::Truncated,
            format!("{omitted} additional warnings omitted by the output limit."),
        ));
        outcome.truncated = true;
    }
    let budget = max.saturating_sub(value_bytes.min(max));
    let mut used = 0;
    let mut kept = 0;
    for line in &outcome.logs {
        // As UTF-8, an unpaired surrogate takes U+FFFD's three bytes.
        used += line.to_string_lossy().len() + 1;
        if used > budget {
            break;
        }
        kept += 1;
    }
    if kept < outcome.logs.len() {
        let total = outcome.logs.len();
        outcome.logs.truncate(kept);
        outcome
            .logs
            .push(format!("[logs truncated: showing {kept} of {total} lines]").into());
        outcome.truncated = true;
    }
    outcome
}

// Compiled programs and modules are immutable and shared across threads.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Compiled>();
    shared::<CompiledModule>();
};
