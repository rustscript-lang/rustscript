//! Focused Core seam tests: pure append, install/rebind and same-VM fragment
//! execution. No frontend/eval semantics are claimed here.

use super::*;
use crate::compiler::capture_certification::CaptureCertification;
use crate::{
    BytecodeBuilder, CallableKind, CallablePrototype, FunctionRegion, LineInfo, ScriptFunction,
};

fn compile_fragment(source: &str) -> crate::compiler::CompiledProgram {
    crate::compile_source(source).expect("fragment source should compile")
}

fn halted_vm(source: &str) -> Vm {
    let compiled = crate::compile_source(source).expect("base source should compile");
    let locals = compiled.locals;
    let mut vm = Vm::new(compiled.program.with_local_count(locals));
    assert_eq!(vm.run().expect("base program should run"), VmStatus::Halted);
    vm
}

fn catalog() -> std::sync::Arc<crate::HostApiCatalog> {
    catalog_with(&[])
}

/// The base catalog plus `extra` functions. Adding functions models an
/// eval-extended catalog: shared functions keep their structural identity but
/// the catalog-wide fingerprint changes.
fn catalog_with(extra: &[&str]) -> std::sync::Arc<crate::HostApiCatalog> {
    let mut builder = crate::HostApiBuilder::new();
    for name in ["frag::alpha", "frag::beta"].iter().chain(extra) {
        builder.function(crate::HostFunctionSchema::with_return(
            *name,
            Vec::new(),
            crate::HostTypeSchema::Int,
        ));
    }
    std::sync::Arc::new(builder.build().expect("catalog"))
}

fn import_program(
    code: Vec<u8>,
    constants: Vec<Value>,
    name: &str,
    schema: Option<crate::HostImportSchema>,
) -> Program {
    let import = HostImport {
        name: name.to_owned(),
        arity: 0,
        return_type: ValueType::Int,
    };
    let schemas = if schema.is_some() {
        vec![schema]
    } else {
        Vec::new()
    };
    Program::with_imports_and_debug(constants, code, vec![import], None)
        .with_optional_host_import_schemas(schemas)
}

/// Decodes the operand words of one code range for relocation assertions.
fn decoded_operands(program: &Program, range: std::ops::Range<u32>) -> Vec<(u8, Vec<u32>)> {
    let mut out = Vec::new();
    let mut ip = range.start as usize;
    let end = range.end as usize;
    while ip < end {
        let opcode = OpCode::try_from(program.code[ip]).expect("valid opcode");
        let operand_len = opcode.operand_len();
        let bytes = &program.code[ip + 1..ip + 1 + operand_len];
        let words = match opcode {
            OpCode::Ldc | OpCode::Br | OpCode::Brfalse => {
                vec![u32::from_le_bytes(bytes.try_into().expect("u32 operand"))]
            }
            OpCode::Call => vec![
                u32::from(u16::from_le_bytes(
                    bytes[..2].try_into().expect("call index"),
                )),
                u32::from(bytes[2]),
            ],
            OpCode::CallScript => vec![
                u32::from_le_bytes(bytes[..4].try_into().expect("callscript id")),
                u32::from(bytes[4]),
            ],
            _ => Vec::new(),
        };
        out.push((program.code[ip], words));
        ip += 1 + operand_len;
    }
    out
}

#[test]
fn fragment_append_relocates_ids_operands_schema_and_bindings() {
    // Parent: one catalog import, one constant, one instruction.
    let catalog = catalog();
    let alpha_schema = crate::catalog_import_schemas(&catalog, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let mut parent_code = BytecodeBuilder::new();
    parent_code.ldc(0);
    parent_code.ret();
    let parent = import_program(
        parent_code.finish(),
        vec![Value::Int(100)],
        "frag::alpha",
        Some(alpha_schema),
    );

    // Fragment: legacy imports (empty schema table), one prototype/script
    // function, and Ldc + Brfalse + CallScript + Call operands.
    let mut fragment_code = BytecodeBuilder::new();
    fragment_code.ldc(0); // 0..5
    fragment_code.call_script(0, 0); // 5..11
    fragment_code.brfalse(16); // 11..16
    fragment_code.call(0, 0); // 16..20
    fragment_code.ret(); // 20..21
    let fragment = Program::with_imports_and_debug(
        vec![Value::Int(7)],
        fragment_code.finish(),
        vec![HostImport {
            name: "frag::beta".to_owned(),
            arity: 0,
            return_type: ValueType::Int,
        }],
        Some(crate::DebugInfo {
            source: None,
            lines: vec![LineInfo { offset: 5, line: 2 }],
            functions: Vec::new(),
            locals: Vec::new(),
        }),
    )
    .with_local_count(2)
    .with_callable_metadata(
        vec![ScriptFunction {
            entry_ip: 0,
            end_ip: 21,
        }],
        vec![CallablePrototype {
            kind: CallableKind::FunctionItem,
            target: CallableTarget::ScriptFunction(0),
            arity: 0,
            frame_local_count: 2,
            parameter_slots: Vec::new(),
            capture_source_slots: Vec::new(),
            capture_slots: Vec::new(),
            capture_modes: Vec::new(),
            self_slot: None,
            schema: None,
        }],
        vec![FunctionRegion {
            start_ip: 0,
            end_ip: 21,
            prototype_id: None,
        }],
        vec![RootCallableBinding {
            local_slot: 1,
            prototype_id: 0,
        }],
    );

    let delta_code = parent.code.len() as u32;
    let delta_const = parent.constants.len() as u32;
    let delta_import = parent.imports.len() as u16;
    let delta_proto = parent.callable_prototypes.len() as u32;
    let delta_script = parent.script_functions.len() as u32;

    let fragment_ops = decoded_operands(&fragment, 0..fragment.code.len() as u32);
    let appended = parent
        .append_fragment(fragment, 2, Some("unit"), &FragmentBudget::default())
        .expect("append should succeed");
    let entry = appended.entry.clone();
    let merged = &appended.program;

    // Dense append: entry ids sit after every fragment-owned id.
    assert_eq!(entry.prototypes, delta_proto..delta_proto + 1);
    assert_eq!(entry.prototype_id, delta_proto + 1);
    assert_eq!(entry.code, delta_code..delta_code + 21);
    assert_eq!(entry.constants, delta_const..delta_const + 1);
    assert_eq!(entry.local_count, 2);
    assert_eq!(entry.label.as_deref(), Some("unit"));

    // Parent artifacts are byte-identical at the front.
    assert_eq!(merged.code[..delta_code as usize], parent.code[..]);
    assert_eq!(
        merged.constants[..delta_const as usize],
        parent.constants[..]
    );
    assert_eq!(merged.imports[..delta_import as usize], parent.imports[..]);
    assert_eq!(
        merged.callable_prototypes[..delta_proto as usize],
        parent.callable_prototypes[..]
    );
    assert_eq!(
        merged.script_functions[..delta_script as usize],
        parent.script_functions[..]
    );
    assert_eq!(merged.root_callable_bindings, parent.root_callable_bindings);

    // Schema padding: parent Some + fragment legacy None stays aligned.
    assert_eq!(merged.imports.len(), 2);
    assert_eq!(merged.imports[1].name, "frag::beta");
    assert_eq!(merged.host_import_schemas().len(), 2);
    assert!(merged.host_import_schemas()[0].is_some());
    assert!(merged.host_import_schemas()[1].is_none());

    // Operands relocated exactly once.
    let merged_ops = decoded_operands(merged, entry.code.clone());
    assert_eq!(merged_ops.len(), fragment_ops.len());
    for ((opcode, words), (merged_opcode, merged_words)) in
        fragment_ops.iter().zip(merged_ops.iter())
    {
        assert_eq!(opcode, merged_opcode);
        match OpCode::try_from(*opcode).unwrap() {
            OpCode::Ldc => assert_eq!(merged_words[0], words[0] + delta_const),
            OpCode::Br | OpCode::Brfalse => {
                assert_eq!(merged_words[0], words[0] + delta_code)
            }
            OpCode::Call if words[0] < u32::from(0xFF8Cu16) => {
                assert_eq!(merged_words[0], words[0] + u32::from(delta_import))
            }
            OpCode::CallScript => assert_eq!(merged_words[0], words[0] + delta_proto),
            _ => assert_eq!(merged_words, words),
        }
    }

    // Metadata relocation.
    let prototype = &merged.callable_prototypes[delta_proto as usize];
    assert_eq!(
        prototype.target,
        CallableTarget::ScriptFunction(delta_script)
    );
    assert_eq!(
        merged.script_functions[delta_script as usize],
        ScriptFunction {
            entry_ip: delta_code,
            end_ip: delta_code + 21,
        }
    );
    assert_eq!(
        merged.function_regions[0],
        FunctionRegion {
            start_ip: delta_code,
            end_ip: delta_code + 21,
            prototype_id: None,
        }
    );
    assert_eq!(
        entry.root_callable_bindings,
        vec![RootCallableBinding {
            local_slot: 1,
            prototype_id: delta_proto,
        }]
    );
    assert_eq!(
        entry.debug.as_ref().unwrap().lines[0],
        LineInfo {
            offset: 5 + delta_code,
            line: 2
        }
    );
    // Fragment exports never become addressable; the completion is the result.
    assert_eq!(merged.exported_callables, parent.exported_callables);
}

#[test]
fn fragment_append_is_repeatable_and_preserves_prior_entries() {
    let base = Program::new(vec![Value::Int(1)], vec![OpCode::Ret as u8]);
    let first = base
        .append_fragment(
            Program::new(vec![Value::Int(2)], vec![OpCode::Ret as u8]),
            0,
            Some("first"),
            &FragmentBudget::default(),
        )
        .expect("first append");
    let second = first
        .program
        .append_fragment(
            Program::new(vec![Value::Int(3)], vec![OpCode::Ret as u8]),
            0,
            Some("second"),
            &FragmentBudget::default(),
        )
        .expect("second append");
    assert_eq!(second.program.fragment_entries().len(), 2);
    assert_eq!(
        second.program.fragment_entries()[0],
        first.entry,
        "prior append records keep their ids/ranges across a later append"
    );
    assert_eq!(second.entry.prototype_id, first.entry.prototype_id + 1);
    assert_eq!(second.entry.code.start, 2);
}

#[test]
fn fragment_append_fails_closed() {
    let base = Program::new(vec![Value::Int(1)], vec![OpCode::Ret as u8]);

    // Budget exhaustion leaves the parent untouched.
    let budget = FragmentBudget {
        max_entries: 0,
        ..FragmentBudget::default()
    };
    let error = base
        .append_fragment(
            Program::new(Vec::new(), vec![OpCode::Ret as u8]),
            0,
            None,
            &budget,
        )
        .expect_err("budget must reject");
    assert!(matches!(error, AppendError::BudgetExceeded { .. }));
    assert!(base.fragment_entries().is_empty());

    // A jump outside the fragment is rejected rather than relocated.
    let mut code = BytecodeBuilder::new();
    code.br(100);
    code.ret();
    let error = base
        .append_fragment(
            Program::new(Vec::new(), code.finish()),
            0,
            None,
            &FragmentBudget::default(),
        )
        .expect_err("bad jump must reject");
    assert_eq!(error, AppendError::InvalidJumpTarget { target: 100 });

    // A fragment call that names an import slot its own table does not declare
    // is rejected instead of being shifted onto an unrelated slot.
    let mut fragment_code = BytecodeBuilder::new();
    fragment_code.call(1, 0);
    fragment_code.ret();
    let error = base
        .append_fragment(
            Program::with_imports_and_debug(
                Vec::new(),
                fragment_code.finish(),
                vec![int_import("frag::only")],
                None,
            ),
            0,
            None,
            &FragmentBudget::default(),
        )
        .expect_err("out-of-table call must reject");
    assert_eq!(error, AppendError::InvalidHostImport(1));

    // A merged import table that would push a slot into the builtin
    // call-index range is rejected rather than silently reinterpreting the
    // call.
    let builtin_base = 0xFF8Cusize;
    let mut parent_code = BytecodeBuilder::new();
    parent_code.ret();
    let imports = (0..builtin_base)
        .map(|index| HostImport {
            name: format!("frag::import{index}"),
            arity: 0,
            return_type: ValueType::Int,
        })
        .collect::<Vec<_>>();
    let parent = Program::with_imports_and_debug(Vec::new(), parent_code.finish(), imports, None);
    let mut fragment_code = BytecodeBuilder::new();
    fragment_code.call(0, 0);
    fragment_code.ret();
    let error = parent
        .append_fragment(
            Program::with_imports_and_debug(
                Vec::new(),
                fragment_code.finish(),
                vec![int_import("frag::late")],
                None,
            ),
            0,
            None,
            &FragmentBudget::default(),
        )
        .expect_err("slot collision must reject");
    assert!(matches!(error, AppendError::IndexOverflow { .. }));
}

#[test]
fn fragment_install_rebinds_engine_and_preserves_interpreter_state() {
    let mut vm = halted_vm("pub fn base_add() -> int { 41 } let base = 0; base;");
    let _ = vm.instance.stack.pop();
    let parent_callable = vm
        .resolve_exported_callable("base_add")
        .expect("exported parent callable");

    // Force the program cache key so the invalidation is observable.
    let program = vm.program.clone();
    let before_key = vm.engine.ensure_program_cache_key(&program);
    assert!(vm.engine.program_cache_key_ready);

    let saved_ip = vm.instance.ip;
    let saved_stack = vm.instance.stack.len();
    let saved_frames = vm.instance.execution_frames.len();
    let saved_locals = vm.instance.locals.len();
    let saved_depth = vm.instance.call_depth;
    let saved_owned = vm.instance.owned_callables.len();

    let entry = vm
        .append_compiled_fragment(
            compile_fragment("fn inner() -> int { 7 } inner() + 35;"),
            None,
        )
        .expect("fragment append should succeed");

    assert!(!vm.engine.program_cache_key_ready);
    let program = vm.program.clone();
    let after_key = vm.engine.ensure_program_cache_key(&program);
    assert_ne!(before_key, after_key);
    assert!(vm.engine.native_traces.is_empty());
    assert!(vm.engine.aot_program.is_none());

    assert_eq!(vm.instance.ip, saved_ip);
    assert_eq!(vm.instance.stack.len(), saved_stack);
    assert_eq!(vm.instance.execution_frames.len(), saved_frames);
    assert_eq!(vm.instance.locals.len(), saved_locals);
    assert_eq!(vm.instance.call_depth, saved_depth);
    assert_eq!(vm.instance.owned_callables.len(), saved_owned);

    // A callable captured before the swap still resolves and runs afterwards.
    assert_eq!(
        vm.invoke_callable(parent_callable, &[])
            .expect("parent callable"),
        Value::Int(41)
    );

    // The appended entry is resolvable and callable on the same halted VM.
    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("fragment entry"),
        Value::Int(42)
    );
}

#[test]
fn fragment_entry_runs_top_level_function_call_on_halted_vm() {
    let mut vm = halted_vm("let base = 40; base;");
    let _ = vm.instance.stack.pop();
    let entry = vm
        .append_compiled_fragment(
            compile_fragment("fn inner() -> int { 7 } let one = 1; inner() + one + 34;"),
            None,
        )
        .expect("fragment append");

    let saved_ip = vm.instance.ip;
    let saved_stack = vm.instance.stack.len();
    let saved_frames = vm.instance.execution_frames.len();
    let saved_locals = vm.instance.locals.len();
    let saved_depth = vm.instance.call_depth;
    let saved_iterators = vm.instance.map_iterators.len();

    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("entry run"),
        Value::Int(42)
    );

    assert_eq!(vm.instance.ip, saved_ip);
    assert_eq!(vm.instance.stack.len(), saved_stack);
    assert_eq!(vm.instance.execution_frames.len(), saved_frames);
    assert_eq!(vm.instance.locals.len(), saved_locals);
    assert_eq!(vm.instance.call_depth, saved_depth);
    assert!(vm.instance.host_return.is_none());
    assert_eq!(vm.instance.map_iterators.len(), saved_iterators);

    // Re-entrant entry execution is repeatable on the same VM.
    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("repeat"),
        Value::Int(42)
    );
}

#[test]
fn fragment_entry_runs_from_pristine_root_halt_frame() {
    // A never-started VM carries exactly one root `Halt` frame; the entry must
    // accept it (only a foreign/non-root live stack is rejected).
    let compiled = crate::compile_source("let unused = 0; unused;").expect("base compile");
    let locals = compiled.locals;
    let mut vm = Vm::new(compiled.program.with_local_count(locals));
    assert_eq!(vm.instance.execution_frames.len(), 1);
    let entry = vm
        .append_compiled_fragment(compile_fragment("1 + 1;"), None)
        .expect("fragment append");
    let baseline_locals = vm.instance.locals.len();
    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("entry run"),
        Value::Int(2)
    );
    assert_eq!(vm.instance.execution_frames.len(), 1);
    assert_eq!(vm.instance.locals.len(), baseline_locals);
    assert_eq!(vm.instance.call_depth, 0);
}

#[test]
fn fragment_entry_installs_its_own_root_bindings() {
    // `inner` is used as a value, so the fragment compiler materializes a root
    // callable binding. The entry frame must install that binding (A2), and the
    // call must resolve through it.
    let mut vm = halted_vm("pub fn parent_fn() -> int { 1 } let base = 0; base;");
    let _ = vm.instance.stack.pop();
    let compiled = compile_fragment("fn inner() -> int { 7 } let f = inner; f() + 35;");
    assert!(
        !compiled.program.root_callable_bindings.is_empty(),
        "fragment should materialize its own binding"
    );
    let parent_bindings = vm.program.root_callable_bindings.len();
    let entry = vm
        .append_compiled_fragment(compiled, None)
        .expect("fragment append");
    assert!(!entry.root_callable_bindings.is_empty());
    assert_eq!(vm.program.root_callable_bindings.len(), parent_bindings);
    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("entry run"),
        Value::Int(42)
    );
}

#[test]
fn fragment_entry_guest_error_surfaces_unchanged_and_unwinds() {
    let mut vm = halted_vm("let base = 1; base;");
    let _ = vm.instance.stack.pop();
    let entry = vm
        .append_compiled_fragment(compile_fragment("let z = 0; 1 / z;"), None)
        .expect("fragment append");
    let baseline_frames = vm.instance.execution_frames.len();
    let baseline_locals = vm.instance.locals.len();
    let baseline_stack = vm.instance.stack.len();

    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("guest runtime error must surface");
    assert!(matches!(error, VmError::DivisionByZero));
    assert_eq!(vm.instance.execution_frames.len(), baseline_frames);
    assert_eq!(vm.instance.locals.len(), baseline_locals);
    assert_eq!(vm.instance.stack.len(), baseline_stack);
}

#[test]
fn fragment_entry_out_of_fuel_preserves_reason() {
    let mut vm = halted_vm("let base = 0; base;");
    let _ = vm.instance.stack.pop();
    let entry = vm
        .append_compiled_fragment(
            compile_fragment("let mut n = 0; while n < 1000 { n = n + 1; } n;"),
            None,
        )
        .expect("fragment append");

    vm.set_fuel(4);
    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("fuel exhaustion");
    match error {
        VmError::OutOfFuel { needed, remaining } => {
            assert!(needed > 0, "fuel error keeps its accounting payload");
            assert!(remaining <= 4);
        }
        other => panic!("expected OutOfFuel, got {other:?}"),
    }
    // The nested driver must not have converted exhaustion into a yield or a
    // collapsed frame-state error, and the VM stays resettable.
    assert!(vm.instance.execution_frames.is_empty() || vm.instance.execution_frames.len() == 1);
    vm.clear_fuel();
    vm.reset_for_reuse().expect("vm should stay reusable");
}

#[test]
fn fragment_install_rejects_native_dispatch() {
    let mut vm = halted_vm("let base = 0; base;");
    let _ = vm.instance.stack.pop();
    // Simulate a live native dispatch entry without executing native code.
    vm.engine.native_entry_depth = 1;
    let error = vm
        .append_compiled_fragment(compile_fragment("1 + 1;"), None)
        .expect_err("install behind native code must refuse");
    assert!(matches!(
        error,
        FragmentError::Frame(VmError::InvalidFrameState(_))
    ));
    vm.engine.native_entry_depth = 0;
    assert!(vm.program.fragment_entries().is_empty());
}

#[test]
fn fragment_capture_certification_extends_or_revokes() {
    // Certified parent + certified fragment keeps issuance authority.
    let mut certified = crate::compile_source_with_capture_certification("let a = 1; a;")
        .expect("certified compile")
        .into_vm()
        .expect("certified vm");
    assert!(certified.capture_certification_stats().unwrap().valid);
    let fragment = compile_fragment("let b = 2; b;");
    let facts = CaptureCertification {
        prototypes: vec![Vec::new(); fragment.program.callable_prototypes.len()],
        creation_sites: Vec::new(),
    };
    let fragment_locals = fragment.locals;
    let appended = certified
        .program
        .append_fragment(
            fragment.program,
            fragment_locals,
            Some("certified"),
            &FragmentBudget::default(),
        )
        .expect("certified append");
    certified
        .install_appended_program_certified(appended, Some(facts))
        .expect("certified install");
    assert!(certified.capture_certification_stats().unwrap().valid);

    // Certified parent + plain fragment revokes instead of trusting a partly
    // unknown program.
    let plain = compile_fragment("let c = 3; c;");
    certified
        .append_compiled_fragment(plain, None)
        .expect("plain append");
    assert!(!certified.capture_certification_stats().unwrap().valid);
}

#[test]
fn fragment_program_is_not_serializable() {
    let base = Program::new(Vec::new(), vec![OpCode::Ret as u8]);
    let appended = base
        .append_fragment(
            Program::new(Vec::new(), vec![OpCode::Ret as u8]),
            0,
            None,
            &FragmentBudget::default(),
        )
        .expect("append");
    assert!(matches!(
        crate::vmbc::encode_program(&appended.program),
        Err(crate::WireError::FragmentProgramNotSerializable)
    ));
    // The un-appended parent still encodes.
    assert!(crate::vmbc::encode_program(&base).is_ok());
}

// ---------------------------------------------------------------------------
// Stage B: re-entrant invocation from a live host dispatch
//
// The seam admits a fragment entry from exactly two states: a halted VM, and
// a host function executing at a `Call` site. These tests drive the second
// state through real host dispatch (`Vm::bind_function` + `Vm::run`), so the
// save/restore contract is exercised against the interpreter rather than a
// hand-placed frame stack.
// ---------------------------------------------------------------------------

use crate::vm::host::{CallOutcome, CallReturn, HostFunction, HostFunctionRegistry};
use std::sync::atomic::{AtomicU64, Ordering};

/// Everything the fragment seam promises to restore around a nested entry.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CallerState {
    ip: usize,
    stack_len: usize,
    locals_len: usize,
    frames: Vec<VmExecutionFrameSnapshot>,
    call_depth: usize,
    map_iterators_len: usize,
    owned_callables: usize,
    capture_cells: usize,
    shared_capture_slots: usize,
    host_return_present: bool,
}

impl CallerState {
    fn of(vm: &Vm) -> Self {
        Self {
            ip: vm.instance.ip,
            stack_len: vm.instance.stack.len(),
            locals_len: vm.instance.locals.len(),
            frames: vm.execution_frames(),
            call_depth: vm.instance.call_depth,
            map_iterators_len: vm.instance.map_iterators.len(),
            owned_callables: vm.instance.owned_callables.len(),
            capture_cells: vm.instance.capture_cells.len(),
            shared_capture_slots: vm.instance.shared_capture_slots.len(),
            host_return_present: vm.instance.host_return.is_some(),
        }
    }

    /// Every interpreter field the seam promises to restore. `owned_callables`
    /// is the one deliberate effect: the nested entry's callable stays
    /// registered with the VM after the run (it is owned, not a leak), so it is
    /// compared separately by the tests.
    fn matches_restored(&self, other: &Self) -> bool {
        self.ip == other.ip
            && self.stack_len == other.stack_len
            && self.locals_len == other.locals_len
            && self.frames == other.frames
            && self.call_depth == other.call_depth
            && self.map_iterators_len == other.map_iterators_len
            && self.capture_cells == other.capture_cells
            && self.shared_capture_slots == other.shared_capture_slots
            && self.host_return_present == other.host_return_present
    }
}

fn fragment_frame_error(error: FragmentError) -> VmError {
    match error {
        FragmentError::Frame(error) => error,
        other => VmError::HostError(other.to_string()),
    }
}

/// One parent program: `host::eval_once()` then `host::tick()`, added. The
/// tick proves the instruction after the host call runs exactly once.
fn mid_run_parent_program(local_count: usize) -> Program {
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.call(1, 0);
    code.add();
    code.ret();
    let imports = vec![
        HostImport {
            name: "test::eval_once".to_owned(),
            arity: 0,
            return_type: ValueType::Int,
        },
        HostImport {
            name: "test::tick".to_owned(),
            arity: 0,
            return_type: ValueType::Int,
        },
    ];
    Program::with_imports_and_debug(Vec::new(), code.finish(), imports, None)
        .with_local_count(local_count)
}

/// Host call that appends a source fragment to the running program and runs it
/// on the same VM, recording the caller state it observed across the nested run.
struct AppendAndRunHost {
    source: &'static str,
    observed: Arc<Mutex<Vec<(CallerState, CallerState, Value)>>>,
}

impl HostFunction for AppendAndRunHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        let before = CallerState::of(vm);
        let entry = vm
            .append_compiled_fragment(compile_fragment(self.source), Some("eval"))
            .map_err(fragment_frame_error)?;
        let value = vm.call_fragment_entry(entry.prototype_id, &[])?;
        let after = CallerState::of(vm);
        self.observed
            .lock()
            .expect("observed lock")
            .push((before, after, value.clone()));
        Ok(CallOutcome::Return(CallReturn::one(value)))
    }
}

struct TickHost {
    ticks: Arc<AtomicU64>,
}

impl HostFunction for TickHost {
    fn call(&mut self, _vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        self.ticks.fetch_add(1, Ordering::SeqCst);
        Ok(CallOutcome::Return(CallReturn::one(Value::Int(0))))
    }
}

#[test]
fn fragment_reentrant_entry_from_live_host_call_restores_caller_state() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let ticks = Arc::new(AtomicU64::new(0));
    let mut vm = Vm::new(mid_run_parent_program(0));
    vm.bind_function(
        "test::eval_once",
        Box::new(AppendAndRunHost {
            source: "fn double(x: int) -> int { x * 2 } let base = 21; double(base);",
            observed: Arc::clone(&observed),
        }),
    );
    vm.bind_function(
        "test::tick",
        Box::new(TickHost {
            ticks: Arc::clone(&ticks),
        }),
    );

    assert_eq!(
        vm.run().expect("mid-run fragment host call must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(42)]);
    assert_eq!(
        ticks.load(Ordering::SeqCst),
        1,
        "the instruction after the host call executes exactly once"
    );
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    assert_eq!(vm.instance.fragment_call_depth, 0);

    let observed = observed.lock().expect("observed lock");
    let (before, after, value) = observed.first().expect("one nested run");
    assert_eq!(value, &Value::Int(42), "fragment completed and returned");
    assert!(
        before.matches_restored(after),
        "ip, stack, frames, locals, call depth, map iterators, host return unchanged:\n before {before:?}\n after  {after:?}"
    );
    assert_eq!(
        after.owned_callables,
        before.owned_callables + 1,
        "only the nested entry's owned callable was registered"
    );
    assert_eq!(before.frames.len(), 1, "the caller's root frame is live");
    assert_eq!(
        before.ip, 4,
        "the host call advanced ip past its own operands"
    );
    assert!(!before.host_return_present, "no stray host result");
}

/// Single-import parent: `host::eval_outer()` then `Ret`.
fn single_import_parent_program(name: &str) -> Program {
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![HostImport {
            name: name.to_owned(),
            arity: 0,
            return_type: ValueType::Int,
        }],
        None,
    )
}

/// Host call that appends a raw fragment (which itself calls another host
/// function) mid-run, installs it while frames are live, and invokes the entry.
struct NestedOuterHost {
    depths: Arc<Mutex<Vec<usize>>>,
}

impl HostFunction for NestedOuterHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        self.depths
            .lock()
            .expect("depth lock")
            .push(vm.instance.fragment_call_depth);
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        let fragment = Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![HostImport {
                name: "test::eval_inner".to_owned(),
                arity: 0,
                return_type: ValueType::Int,
            }],
            None,
        );
        let budget = vm.fragment_budget();
        let appended = vm
            .program
            .append_fragment(fragment, 0, Some("nested-outer"), &budget)
            .map_err(|error| fragment_frame_error(FragmentError::Append(error)))?;
        // Install with live interpreter frames: append-only numbering keeps the
        // caller's ids valid.
        let entry = vm
            .install_appended_program(appended)
            .map_err(fragment_frame_error)?;
        let value = vm.call_fragment_entry(entry.prototype_id, &[])?;
        Ok(CallOutcome::Return(CallReturn::one(value)))
    }
}

/// Second-level host call: records its nesting depth, then appends and runs a
/// source fragment of its own.
struct NestedInnerHost {
    depths: Arc<Mutex<Vec<usize>>>,
    source: &'static str,
}

impl HostFunction for NestedInnerHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        self.depths
            .lock()
            .expect("depth lock")
            .push(vm.instance.fragment_call_depth);
        let entry = vm
            .append_compiled_fragment(compile_fragment(self.source), Some("eval-inner"))
            .map_err(fragment_frame_error)?;
        let value = vm.call_fragment_entry(entry.prototype_id, &[])?;
        Ok(CallOutcome::Return(CallReturn::one(value)))
    }
}

fn nested_vm(depths: Arc<Mutex<Vec<usize>>>, max_depth: usize) -> Vm {
    let mut vm = Vm::new(single_import_parent_program("test::eval_outer"));
    vm.set_max_fragment_call_depth(max_depth)
        .expect("fragment depth limit");
    vm.bind_function(
        "test::eval_outer",
        Box::new(NestedOuterHost {
            depths: Arc::clone(&depths),
        }),
    );
    vm.bind_function(
        "test::eval_inner",
        Box::new(NestedInnerHost {
            depths,
            source: "let n = 5; n;",
        }),
    );
    vm
}

#[test]
fn fragment_reentrant_nested_fragment_chain_completes_and_unwinds() {
    let depths = Arc::new(Mutex::new(Vec::new()));
    let mut vm = nested_vm(Arc::clone(&depths), DEFAULT_MAX_FRAGMENT_CALL_DEPTH);

    assert_eq!(
        vm.run()
            .expect("fragment -> host -> fragment must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(5)]);
    // Two levels of suspension were live at the inner host call.
    assert_eq!(
        *depths.lock().expect("depth lock"),
        vec![0, 1],
        "outer host runs at depth 0, the nested host at depth 1"
    );
    assert_eq!(vm.instance.fragment_call_depth, 0);
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    assert_eq!(vm.instance.call_depth, 0);
    assert!(vm.execution_frames().is_empty());
    assert_eq!(
        vm.program.fragment_entries().len(),
        2,
        "both fragments were appended and installed mid-run"
    );
}

#[test]
fn fragment_reentrant_call_depth_guard_fails_closed() {
    let depths = Arc::new(Mutex::new(Vec::new()));
    let mut vm = nested_vm(Arc::clone(&depths), 1);

    let error = vm.run().expect_err("second nesting level must be refused");
    assert!(
        matches!(error, VmError::CallStackOverflow { limit } if limit == 1),
        "typed depth guard, got {error:?}"
    );
    assert_eq!(
        *depths.lock().expect("depth lock"),
        vec![0, 1],
        "the rejected call never entered its fragment frame"
    );
    // The whole chain unwound: no leaked counters, and the VM stays resettable.
    assert_eq!(vm.instance.fragment_call_depth, 0);
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    assert!(vm.execution_frames().len() <= 1);
    vm.reset_for_reuse()
        .expect("vm stays reusable after a refused nesting");
}

#[test]
fn fragment_reentrant_rejects_unsupported_live_states() {
    let mut vm = halted_vm("let base = 0; base;");
    let _ = vm.instance.stack.pop();
    let entry = vm
        .append_compiled_fragment(compile_fragment("1 + 1;"), None)
        .expect("fragment append");

    // A live script frame outside a host dispatch is not a legal boundary.
    vm.instance.execution_frames.push(ExecutionFrame {
        continuation: FrameContinuation::ResumeBytecode { return_ip: 0 },
        operand_stack_base: 0,
        local_base: 0,
        local_count: 0,
        prototype_id: Some(0),
    });
    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("live frames outside a dispatch must be rejected");
    assert!(
        matches!(
            error,
            VmError::InvalidFrameState("fragment call requires a halted VM or host dispatch")
        ),
        "typed frame-state error, got {error:?}"
    );
    assert_eq!(vm.instance.fragment_call_depth, 0);
    vm.instance.execution_frames.pop();

    // Native/JIT dispatch is refused even when frames look halted, because the
    // program swap would invalidate live code and constant addresses.
    vm.engine.native_entry_depth = 1;
    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("native dispatch must be rejected");
    assert!(
        matches!(
            error,
            VmError::InvalidFrameState("fragment call inside native execution")
        ),
        "typed native guard, got {error:?}"
    );
    vm.engine.native_entry_depth = 0;

    // The halted baseline still admits the entry afterwards.
    assert_eq!(
        vm.call_fragment_entry(entry.prototype_id, &[])
            .expect("halted baseline"),
        Value::Int(2)
    );
}

#[test]
fn fragment_reentrant_out_of_fuel_preserves_reason_and_outer_resumes() {
    let fuel_errors = Arc::new(Mutex::new(Vec::new()));
    let caller_iterators = Arc::new(Mutex::new(Vec::new()));
    let ticks = Arc::new(AtomicU64::new(0));
    let mut vm = Vm::new(mid_run_parent_program(0));
    vm.bind_function(
        "test::eval_once",
        Box::new(FuelEvalHost {
            source: "let mut n = 0; while n < 1000 { n = n + 1; } n;",
            fuel_errors: Arc::clone(&fuel_errors),
            caller_iterators: Arc::clone(&caller_iterators),
        }),
    );
    vm.bind_function(
        "test::tick",
        Box::new(TickHost {
            ticks: Arc::clone(&ticks),
        }),
    );
    // The caller owns an open map iterator across the nested run.
    let map = Value::map(vec![(Value::string("k"), Value::Int(1))]);
    let Value::Map(map) = map else {
        unreachable!("map value")
    };
    vm.instance
        .map_iterators
        .push(vec![Some(crate::vm::map_iter::MapIteratorState::new(map))]);
    vm.set_fuel(4);

    assert_eq!(
        vm.run().expect("refuelled outer run must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(9)], "the host fallback was used");
    assert_eq!(ticks.load(Ordering::SeqCst), 1);

    let fuel_errors = fuel_errors.lock().expect("fuel lock");
    let (needed, remaining) = *fuel_errors.first().expect("one inner fuel failure");
    assert!(needed > 0, "OutOfFuel keeps its accounting payload");
    assert!(remaining <= 4);
    assert_eq!(
        *caller_iterators.lock().expect("iterator lock"),
        vec![true],
        "the nested failure did not run the caller's boundary cleanup"
    );
    assert_eq!(vm.instance.fragment_call_depth, 0);
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    vm.clear_fuel();
    vm.reset_for_reuse()
        .expect("vm stays reusable after a mid-run fuel failure");
}

/// Host call that runs an over-budget fragment, records the exact error, then
/// refuels and returns a fallback so the enclosing script can be shown to
/// continue at the instruction after the host call.
struct FuelEvalHost {
    source: &'static str,
    fuel_errors: Arc<Mutex<Vec<(u64, u64)>>>,
    caller_iterators: Arc<Mutex<Vec<bool>>>,
}

impl HostFunction for FuelEvalHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        let entry = vm
            .append_compiled_fragment(compile_fragment(self.source), Some("fuel"))
            .map_err(fragment_frame_error)?;
        match vm.call_fragment_entry(entry.prototype_id, &[]) {
            Ok(value) => Ok(CallOutcome::Return(CallReturn::one(value))),
            Err(VmError::OutOfFuel { needed, remaining }) => {
                self.fuel_errors
                    .lock()
                    .expect("fuel lock")
                    .push((needed, remaining));
                // The nested driver must not run the caller's boundary cleanup:
                // the caller's live map iterator is still open here.
                let caller_live = vm
                    .instance
                    .map_iterators
                    .iter()
                    .flat_map(|frame| frame.iter())
                    .any(Option::is_some);
                self.caller_iterators
                    .lock()
                    .expect("iterator lock")
                    .push(caller_live);
                vm.add_fuel(1024)?;
                Ok(CallOutcome::Return(CallReturn::one(Value::Int(9))))
            }
            Err(other) => Err(other),
        }
    }
}

#[test]
fn fragment_reentrant_jit_caller_reaches_interpreter_boundary() {
    // A JIT-compiled hot loop whose body calls a host function. Host calls are
    // trace terminals on this VM: native code exits to the interpreter before
    // dispatching, so the seam always observes `native_entry_depth == 0` and a
    // mid-run append/call is admissible. This test pins that boundary — if a
    // future backend starts dispatching user host functions from native code,
    // the typed guard must fire instead, and this assertion is where it shows.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut code = BytecodeBuilder::new();
    code.ldc(0);
    code.stloc(0);
    let loop_ip = code.position();
    code.ldloc(0);
    code.ldc(1);
    code.clt();
    let brfalse_operand_at = code.position() + 1;
    code.brfalse(0);
    code.call(0, 0);
    code.pop();
    code.ldloc(0);
    code.ldc(2);
    code.add();
    code.stloc(0);
    code.br(loop_ip);
    let end_ip = code.position();
    code.ret();
    let mut bytes = code.finish();
    bytes[brfalse_operand_at as usize..brfalse_operand_at as usize + 4]
        .copy_from_slice(&end_ip.to_le_bytes());
    let mut vm = Vm::new(
        Program::with_imports_and_debug(
            vec![Value::Int(0), Value::Int(40), Value::Int(1)],
            bytes,
            vec![HostImport {
                name: "test::native_guard".to_owned(),
                arity: 0,
                return_type: ValueType::Int,
            }],
            None,
        )
        .with_local_count(1),
    );
    vm.set_jit_config(crate::JitConfig {
        enabled: true,
        hot_loop_threshold: 1,
        max_trace_len: 512,
    });
    vm.bind_function(
        "test::native_guard",
        Box::new(NativeGuardHost {
            seen: Arc::clone(&seen),
        }),
    );
    assert_eq!(vm.run().expect("hot loop completes"), VmStatus::Halted);
    assert!(
        vm.jit_native_exec_count() > 0,
        "the loop must actually execute native code"
    );
    assert!(
        vm.stack().is_empty(),
        "the root Halt frame pops without a result"
    );

    let seen = seen.lock().expect("seen lock");
    assert_eq!(seen.len(), 40, "one host call per iteration");
    for (depth, answer) in seen.iter() {
        assert_eq!(*depth, 0, "host calls deopt before dispatching");
        assert!(
            answer.starts_with("completed"),
            "mid-run append/call from a JIT-compiled caller is admissible, saw {answer}"
        );
    }
    // Repeated program swaps inside a hot loop keep every id valid.
    assert_eq!(vm.program.fragment_entries().len(), 40);
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    assert_eq!(vm.instance.fragment_call_depth, 0);
    assert_eq!(vm.instance.call_depth, 0);
}

/// Host function that tries to append and invoke a fragment, recording what the
/// VM answered and the native-entry depth it observed.
struct NativeGuardHost {
    seen: Arc<Mutex<Vec<(u32, String)>>>,
}

impl HostFunction for NativeGuardHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        let depth = vm.engine.native_entry_depth;
        let answer = match vm.append_compiled_fragment(compile_fragment("1 + 1;"), Some("guard")) {
            Ok(entry) => match vm.call_fragment_entry(entry.prototype_id, &[]) {
                Ok(value) => format!("completed {value:?}"),
                Err(error) => error.to_string(),
            },
            Err(error) => fragment_frame_error(error).to_string(),
        };
        self.seen.lock().expect("seen lock").push((depth, answer));
        Ok(CallOutcome::Return(CallReturn::one(Value::Int(0))))
    }
}

#[test]
fn fragment_reentrant_fused_call_ret_returns_once() {
    // `Call` immediately followed by `Ret` takes the fused tail path, which
    // advances `ip` a second time after dispatch. The fragment run must leave
    // the saved `ip` intact so that path executes exactly once.
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut vm = Vm::new(single_import_parent_program("test::eval_once"));
    vm.bind_function(
        "test::eval_once",
        Box::new(AppendAndRunHost {
            source: "let n = 6; n * 7;",
            observed: Arc::clone(&observed),
        }),
    );

    assert_eq!(
        vm.run().expect("fused tail call must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(42)]);

    let observed = observed.lock().expect("observed lock");
    let (before, after, value) = observed.first().expect("one nested run");
    assert_eq!(value, &Value::Int(42));
    assert!(
        before.matches_restored(after),
        "caller state restored exactly"
    );
    assert_eq!(before.ip, 4, "fused path still resumes after the call");
    assert_eq!(before.frames.len(), 1, "the fused Ret pops the root frame");
    assert!(vm.execution_frames().is_empty());
}

#[test]
fn fragment_reentrant_epoch_deadline_preserves_reason_and_outer_resumes() {
    let epoch_errors = Arc::new(Mutex::new(Vec::new()));
    let ticks = Arc::new(AtomicU64::new(0));
    let mut vm = Vm::new(mid_run_parent_program(0));
    vm.bind_function(
        "test::eval_once",
        Box::new(EpochEvalHost {
            source: "let mut n = 0; while n < 1000 { n = n + 1; } n;",
            epoch_errors: Arc::clone(&epoch_errors),
        }),
    );
    vm.bind_function(
        "test::tick",
        Box::new(TickHost {
            ticks: Arc::clone(&ticks),
        }),
    );
    vm.set_epoch_deadline(4).expect("epoch deadline");

    assert_eq!(
        vm.run()
            .expect("outer run must complete once the deadline is lifted"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(9)], "the host fallback was used");
    assert_eq!(ticks.load(Ordering::SeqCst), 1);

    let epoch_errors = epoch_errors.lock().expect("epoch lock");
    let (current, deadline) = *epoch_errors.first().expect("one inner epoch failure");
    assert!(
        current > deadline,
        "EpochDeadlineReached keeps its exact payload ({current} > {deadline})"
    );
    assert_eq!(vm.instance.fragment_call_depth, 0);
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    vm.clear_epoch_deadline();
    vm.reset_for_reuse()
        .expect("vm stays reusable after a mid-run epoch failure");
}

/// Same shape as [`FuelEvalHost`], for the epoch meter.
struct EpochEvalHost {
    source: &'static str,
    epoch_errors: Arc<Mutex<Vec<(u64, u64)>>>,
}

impl HostFunction for EpochEvalHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        let entry = vm
            .append_compiled_fragment(compile_fragment(self.source), Some("epoch"))
            .map_err(fragment_frame_error)?;
        // An external watchdog bump reached past the deadline while the
        // fragment is running; the nested loop must report it as the original
        // `EpochDeadlineReached`, not as a yield or a frame-state collapse.
        vm.increment_epoch_by(10);
        match vm.call_fragment_entry(entry.prototype_id, &[]) {
            Ok(value) => Ok(CallOutcome::Return(CallReturn::one(value))),
            Err(VmError::EpochDeadlineReached { current, deadline }) => {
                self.epoch_errors
                    .lock()
                    .expect("epoch lock")
                    .push((current, deadline));
                vm.clear_epoch_deadline();
                Ok(CallOutcome::Return(CallReturn::one(Value::Int(9))))
            }
            Err(other) => Err(other),
        }
    }
}

#[test]
fn fragment_reentrant_nested_run_keeps_captures_alive() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut vm = Vm::new(mid_run_parent_program(1));
    vm.bind_function(
        "test::eval_once",
        Box::new(AppendAndRunHost {
            source: "let value = 41; let get = || value; get() + 1;",
            observed: Arc::clone(&observed),
        }),
    );
    vm.bind_function(
        "test::tick",
        Box::new(TickHost {
            ticks: Arc::new(AtomicU64::new(0)),
        }),
    );

    // The caller owns a live capture cell in its own frame slot.
    let caller_cell = Arc::new(Mutex::new(Value::Int(41)));
    vm.instance.shared_capture_slots.insert(0);
    vm.instance
        .capture_cells
        .insert(0, Arc::clone(&caller_cell));

    assert_eq!(
        vm.run()
            .expect("fragment with a captured value must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(42)]);

    // The fragment's closure read its captured value during the nested run...
    let observed = observed.lock().expect("observed lock");
    let (before, after, value) = observed.first().expect("one nested run");
    assert_eq!(value, &Value::Int(42));
    assert!(
        before.matches_restored(after),
        "caller capture bookkeeping unchanged:\n before {before:?}\n after  {after:?}"
    );
    assert_eq!(before.capture_cells, 1, "only the caller's cell is live");

    // ...and the nested unwind reclaimed the fragment's own cells without
    // sweeping the caller's.
    assert_eq!(
        vm.instance.capture_cells.len(),
        1,
        "fragment capture cells were reclaimed"
    );
    let survivor = vm
        .instance
        .capture_cells
        .get(&0)
        .expect("caller capture cell survives the nested run");
    assert!(Arc::ptr_eq(survivor, &caller_cell));
    assert_eq!(
        *caller_cell.lock().expect("cell lock"),
        Value::Int(41),
        "caller captured value intact"
    );
    assert!(vm.instance.shared_capture_slots.contains(&0));
}

// ---------------------------------------------------------------------------
// Stage B hardening: dispatch admission and host iterator isolation
//
// A host call may only re-enter the VM when its dispatch is stack-detached, and
// even then the fragment's iterator frames must sit above the in-flight host
// dispatch's own iterator frame and restore it slot for slot.
// ---------------------------------------------------------------------------

/// What one host call observed around a nested fragment run.
struct HostIteratorObservation {
    host_depth: usize,
    dispatch_depth_before: u32,
    borrow_depth_before: u32,
    /// Slot count of the host's own iterator frame on both sides of the run.
    /// The fragment must not add (or remove) slots there, which is what a
    /// colliding iterator depth looks like even when the host's own slot id is
    /// not reused by the guest loop.
    host_frame_slots_before: usize,
    host_frame_slots_after: usize,
    iterators_len_before: usize,
    iterators_len_after: usize,
    host_slot_live_after: bool,
    /// The host's slot still owns the host's map, not the fragment's.
    host_owner_preserved: bool,
    fragment_value: Option<Value>,
    fragment_error: Option<String>,
    /// The host's next entry, advanced *after* the nested run. `None` means the
    /// fragment clobbered or dropped the host iterator.
    host_next_entry: Option<(Value, Value)>,
}

/// Detached (`Dynamic`) host call that owns a live map iterator at its own
/// iterator depth, then runs a fragment that creates, advances and closes
/// iterators of its own.
struct HostIteratorIsolatingFunction {
    source: &'static str,
    observed: Arc<Mutex<Vec<HostIteratorObservation>>>,
}

impl HostFunction for HostIteratorIsolatingFunction {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        let host_depth = vm.instance.call_depth;
        let map = match Value::map(vec![
            (Value::string("first"), Value::Int(1)),
            (Value::string("second"), Value::Int(3)),
        ]) {
            Value::Map(map) => map,
            _ => unreachable!("map literal"),
        };
        vm.init_map_iterator(0, map.clone())?;
        assert!(vm.advance_map_iterator(0)?, "host iterator first entry");
        // Consume the first entry; the iterator stays positioned on it.
        let _ = vm.take_map_iterator_key(0)?;
        let _ = vm.take_map_iterator_value(0)?;
        let host_frame_slots_before = vm
            .instance
            .map_iterators
            .get(host_depth)
            .map(Vec::len)
            .unwrap_or(0);
        let iterators_len_before = vm.instance.map_iterators.len();
        let dispatch_depth_before = vm.instance.host_dispatch_depth;
        let borrow_depth_before = vm.instance.host_borrow_depth;

        let compiled =
            crate::compile_source_with_flavor(self.source, crate::SourceFlavor::RustScript)
                .expect("fragment source should compile");
        let entry = vm
            .append_compiled_fragment(compiled, Some("iter"))
            .map_err(fragment_frame_error)?;
        let (fragment_value, fragment_error) = match vm.call_fragment_entry(entry.prototype_id, &[])
        {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error.to_string())),
        };

        let iterators_len_after = vm.instance.map_iterators.len();
        let host_frame_slots_after = vm
            .instance
            .map_iterators
            .get(host_depth)
            .map(Vec::len)
            .unwrap_or(0);
        let host_slot_live_after = vm
            .instance
            .map_iterators
            .get(host_depth)
            .and_then(|frame| frame.first())
            .is_some_and(Option::is_some);
        let host_owner_preserved = vm
            .instance
            .map_iterators
            .get(host_depth)
            .and_then(|frame| frame.first())
            .and_then(Option::as_ref)
            .is_some_and(|state| Arc::ptr_eq(state.publication_roots().0, &map));
        let host_next_entry = if host_owner_preserved && vm.advance_map_iterator(0)? {
            Some((vm.take_map_iterator_key(0)?, vm.take_map_iterator_value(0)?))
        } else {
            None
        };
        self.observed
            .lock()
            .expect("observed lock")
            .push(HostIteratorObservation {
                host_depth,
                dispatch_depth_before,
                borrow_depth_before,
                host_frame_slots_before,
                host_frame_slots_after,
                iterators_len_before,
                iterators_len_after,
                host_slot_live_after,
                host_owner_preserved,
                fragment_value,
                fragment_error,
                host_next_entry,
            });
        Ok(CallOutcome::Return(CallReturn::one(Value::Int(0))))
    }
}

fn run_iterator_isolating_host(source: &'static str) -> HostIteratorObservation {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut vm = Vm::new(single_import_parent_program("test::iter_host"));
    vm.bind_function(
        "test::iter_host",
        Box::new(HostIteratorIsolatingFunction {
            source,
            observed: Arc::clone(&observed),
        }),
    );
    assert_eq!(
        vm.run().expect("host iterator call must complete"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(0)], "the host returned its result");
    assert_eq!(vm.instance.host_dispatch_depth, 0);
    assert_eq!(vm.instance.host_borrow_depth, 0);
    observed
        .lock()
        .expect("observed lock")
        .pop()
        .expect("one host dispatch")
}

fn assert_host_iterator_isolated(observed: &HostIteratorObservation) {
    assert_eq!(
        observed.host_depth, 1,
        "the host frame is one above the caller"
    );
    assert_eq!(
        observed.dispatch_depth_before, 1,
        "detached dispatch raises the re-entry boundary"
    );
    assert_eq!(
        observed.borrow_depth_before, 0,
        "detached dispatch borrows no operand stack"
    );
    assert!(
        observed.host_slot_live_after,
        "the in-flight host iterator survived the nested run"
    );
    assert!(
        observed.host_owner_preserved,
        "the host frame still owns the host's map, not the fragment's"
    );
    assert_eq!(
        observed.host_frame_slots_after, observed.host_frame_slots_before,
        "the fragment did not add or remove slots in the host's iterator frame"
    );
    assert_eq!(
        observed.iterators_len_after, observed.iterators_len_before,
        "the nested run's iterator frames were removed"
    );
    assert_eq!(
        observed.host_next_entry,
        Some((Value::string("second"), Value::Int(3))),
        "the host iterator kept its position across the nested run"
    );
}

#[test]
fn fragment_reentrant_host_iterator_frame_is_isolated_on_success() {
    let observed = run_iterator_isolating_host(
        "let values: map<int> = {a: 1, b: 9}; \
         let mut total = 0; \
         for (key: string, value: int) in &values { total = total + value; } \
         total;",
    );
    assert_eq!(
        observed.fragment_value,
        Some(Value::Int(10)),
        "the fragment created, advanced and closed its own iterators"
    );
    assert!(observed.fragment_error.is_none());
    assert_host_iterator_isolated(&observed);
}

#[test]
fn fragment_reentrant_host_iterator_frame_is_isolated_on_error() {
    let observed = run_iterator_isolating_host(
        "let values: map<int> = {a: 1, b: 9}; \
         for (key: string, value: int) in &values { \
             let zero: int = 0; \
             let failure: int = 1 / zero; \
         }",
    );
    assert!(
        observed
            .fragment_error
            .as_deref()
            .is_some_and(|error| error.contains("division by zero")),
        "the failing fragment kept its error, got {:?}",
        observed.fragment_error
    );
    assert_host_iterator_isolated(&observed);
}

/// Observation from one stack-borrowed host dispatch that tried to re-enter.
struct StackBorrowObservation {
    dispatch_depth: u32,
    borrow_depth: u32,
    arg_before: Vec<Value>,
    arg_after: Vec<Value>,
    error: String,
}

/// `StackDynamic` host call: the argument slice aliases the live operand stack,
/// so the fragment seam must refuse re-entry instead of letting a nested run
/// push into that vector.
struct StackBorrowReentryHost {
    entry_id: u32,
    observed: Arc<Mutex<Vec<StackBorrowObservation>>>,
}

impl crate::vm::host::HostStackFunction for StackBorrowReentryHost {
    fn call(&mut self, vm: &mut Vm, args: &[Value]) -> VmResult<CallOutcome> {
        let dispatch_depth = vm.instance.host_dispatch_depth;
        let borrow_depth = vm.instance.host_borrow_depth;
        let arg_before = args.to_vec();
        // The rejection must happen before any VM work touches the operand
        // stack, so the borrowed arguments are still readable afterwards.
        let error = vm
            .call_fragment_entry(self.entry_id, &[])
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        let arg_after = args.to_vec();
        self.observed
            .lock()
            .expect("observed lock")
            .push(StackBorrowObservation {
                dispatch_depth,
                borrow_depth,
                arg_before,
                arg_after,
                error,
            });
        Ok(CallOutcome::Return(CallReturn::one(args[0].clone())))
    }
}

/// A detached host body that panics mid-call.
struct PanickingHost;

impl HostFunction for PanickingHost {
    fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        assert_eq!(vm.instance.host_dispatch_depth, 1, "boundary is raised");
        assert_eq!(vm.instance.host_borrow_depth, 0, "no stack borrow");
        panic!("host body panic");
    }
}

#[test]
fn fragment_reentrant_host_panic_clears_dispatch_markers() {
    let mut vm = Vm::new(single_import_parent_program("test::panicking_host"));
    vm.bind_function("test::panicking_host", Box::new(PanickingHost));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vm.run()));
    assert!(outcome.is_err(), "the host panic is re-raised unchanged");
    assert_eq!(
        vm.instance.host_dispatch_depth, 0,
        "a panicking host does not leave the re-entry boundary set"
    );
    assert_eq!(vm.instance.host_borrow_depth, 0);
    assert_eq!(vm.instance.fragment_call_depth, 0);
}

#[test]
fn fragment_reentrant_stack_borrowed_host_dispatch_is_rejected() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut code = BytecodeBuilder::new();
    code.ldc(0);
    code.call(0, 1);
    code.ret();
    let mut vm = Vm::new(
        Program::with_imports_and_debug(
            vec![Value::Int(21)],
            code.finish(),
            vec![HostImport {
                name: "test::stack_host".to_owned(),
                arity: 1,
                return_type: ValueType::Int,
            }],
            None,
        )
        .with_local_count(0),
    );
    let entry = vm
        .append_compiled_fragment(compile_fragment("1 + 1;"), Some("borrow"))
        .expect("fragment append off the borrowed window");
    vm.bind_stack_function(
        "test::stack_host",
        Box::new(StackBorrowReentryHost {
            entry_id: entry.prototype_id,
            observed: Arc::clone(&observed),
        }),
    );

    assert_eq!(
        vm.run().expect("the host completes after the refusal"),
        VmStatus::Halted
    );
    assert_eq!(vm.stack(), &[Value::Int(21)]);
    assert_eq!(vm.instance.host_borrow_depth, 0);
    assert_eq!(vm.instance.host_dispatch_depth, 0);

    let observed = observed.lock().expect("observed lock");
    let observation = observed.first().expect("one host dispatch");
    assert_eq!(
        observation.borrow_depth, 1,
        "the stack-borrowed window is marked"
    );
    assert_eq!(
        observation.dispatch_depth, 0,
        "stack-borrowed dispatch does not raise the re-entry boundary"
    );
    assert_eq!(
        observation.error,
        "invalid execution frame state: fragment call inside stack-borrowed host dispatch",
        "a typed frame-state rejection, not an aliased re-entry"
    );
    assert_eq!(
        observation.arg_after, observation.arg_before,
        "the borrowed operand arguments were not touched"
    );
    assert_eq!(
        vm.program.fragment_entries().len(),
        1,
        "the rejected entry never ran"
    );
}

// ---------------------------------------------------------------------------
// Guest type-name unification at the append seam
// ---------------------------------------------------------------------------

use crate::compiler::ir::StructDeclOrigin;

fn guest_decl(name: &str, body: TypeSchema) -> StructDecl {
    StructDecl {
        name: name.to_string(),
        type_params: Vec::new(),
        body_schema: body,
        origin: StructDeclOrigin::Guest,
    }
}

/// Compiles through the module-loading pipeline, which is the path that mints
/// internal guest type names (`__guest_type_m{module}_s{rank}`) and records
/// declared-name provenance. Plain `compile_source` keeps declared spellings.
fn compile_through_modules(source: &str) -> crate::compiler::CompiledProgram {
    crate::compile_source_with_flavor_and_options(
        source,
        crate::SourceFlavor::RustScript,
        crate::CompileSourceFileOptions::default(),
    )
    .expect("module-pipeline compile")
}

/// Builds the shape the compiler emits for lowered/synthetic guest decls:
/// canonical internal names with no parser semantic index and no declaration
/// span, plus the declared-name provenance the linker records for them.
fn injected_guest_program(decls: &[(&str, &str, TypeSchema)]) -> Program {
    let mut table = HashMap::new();
    let mut names = HashMap::new();
    for (internal, declared, body) in decls {
        table.insert(internal.to_string(), guest_decl(internal, body.clone()));
        names.insert(internal.to_string(), declared.to_string());
    }
    Program::new(Vec::new(), vec![OpCode::Ret as u8])
        .with_named_struct_decls(table)
        .with_guest_type_declared_names(names)
}

/// Legacy programs carry no declared-name provenance.
fn legacy_guest_program(decls: &[(&str, TypeSchema)]) -> Program {
    let mut table = HashMap::new();
    for (internal, body) in decls {
        table.insert(internal.to_string(), guest_decl(internal, body.clone()));
    }
    Program::new(Vec::new(), vec![OpCode::Ret as u8]).with_named_struct_decls(table)
}

fn assert_provenance_matches_decls(program: &Program) {
    let decls = program.named_struct_decls();
    let names = program.guest_type_declared_names();
    assert_eq!(names.len(), decls.len(), "every decl has provenance");
    for key in decls.keys() {
        assert!(names.contains_key(key), "provenance covers {key}");
    }
}

#[test]
fn append_unifies_injected_decls_without_semantic_index_across_shifted_ranks() {
    // Parent: Alpha -> m0_s0, Row { a: Alpha } -> m0_s1.
    let parent = injected_guest_program(&[
        ("__guest_type_m0_s0", "Alpha", TypeSchema::Int),
        (
            "__guest_type_m0_s1",
            "Row",
            TypeSchema::Named("__guest_type_m0_s0".into(), Vec::new()),
        ),
    ]);
    // Fragment: Row { a: Alpha } -> m0_s0, Alpha -> m0_s1 (ranks shifted).
    let fragment = injected_guest_program(&[
        (
            "__guest_type_m0_s0",
            "Row",
            TypeSchema::Named("__guest_type_m0_s1".into(), Vec::new()),
        ),
        ("__guest_type_m0_s1", "Alpha", TypeSchema::Int),
    ]);
    assert_provenance_matches_decls(&parent);
    assert_provenance_matches_decls(&fragment);

    let merged = parent
        .append_fragment(fragment, 0, Some("realm"), &FragmentBudget::default())
        .expect("declared-name unify must succeed");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    assert_eq!(decls["__guest_type_m0_s0"].body_schema, TypeSchema::Int);
    assert_eq!(
        decls["__guest_type_m0_s1"].body_schema,
        TypeSchema::Named("__guest_type_m0_s0".into(), Vec::new()),
        "the unified Row keeps the parent body, rewritten away from the fragment rank"
    );
    assert!(!decls.contains_key("__guest_type_append_e1_s0"));
    assert_provenance_matches_decls(&merged.program);
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_m0_s1"],
        "Row"
    );
}

#[test]
fn append_rekeys_a_fragment_only_type_without_colliding() {
    // Parent Alpha -> s0; fragment Row { a: int } -> s0: same rank, different
    // declared type. The key collision carries no identity.
    let parent = injected_guest_program(&[("__guest_type_m0_s0", "Alpha", TypeSchema::Int)]);
    let fragment = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::Int)]);
    let merged = parent
        .append_fragment(fragment, 0, Some("realm"), &FragmentBudget::default())
        .expect("different declared names never conflict");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    assert!(decls.contains_key("__guest_type_m0_s0"));
    assert!(decls.contains_key("__guest_type_append_e1_s0"));
    assert_eq!(decls["__guest_type_m0_s0"].name, "__guest_type_m0_s0");
    assert_eq!(
        decls["__guest_type_append_e1_s0"].name,
        "__guest_type_append_e1_s0"
    );
    assert_eq!(
        decls["__guest_type_append_e1_s0"].body_schema,
        TypeSchema::Int
    );
    assert_provenance_matches_decls(&merged.program);
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_append_e1_s0"],
        "Row"
    );
}

#[test]
fn append_repeatedly_keeps_the_provenance_invariant() {
    let parent = injected_guest_program(&[
        ("__guest_type_m0_s0", "Alpha", TypeSchema::Int),
        ("__guest_type_m0_s1", "Row", TypeSchema::Int),
    ]);
    let first_fragment =
        injected_guest_program(&[("__guest_type_m0_s0", "Extra", TypeSchema::String)]);
    let first = parent
        .append_fragment(first_fragment, 0, Some("one"), &FragmentBudget::default())
        .expect("first append");
    assert_provenance_matches_decls(&first.program);
    assert_eq!(
        first.program.guest_type_declared_names()["__guest_type_append_e1_s0"],
        "Extra"
    );

    // Second append declares the same `Extra` type at a different rank: it
    // must unify onto the first append's name, and provenance must follow.
    let second_fragment =
        injected_guest_program(&[("__guest_type_m0_s1", "Extra", TypeSchema::String)]);
    let second = first
        .program
        .append_fragment(second_fragment, 0, Some("two"), &FragmentBudget::default())
        .expect("second append");
    assert_provenance_matches_decls(&second.program);
    assert_eq!(second.program.named_struct_decls().len(), 3);
    assert!(
        second
            .program
            .named_struct_decls()
            .contains_key("__guest_type_append_e1_s0")
    );
    assert_eq!(
        second.program.guest_type_declared_names()["__guest_type_append_e1_s0"],
        "Extra"
    );
}

#[test]
fn append_rejects_same_declared_name_with_different_body() {
    // Real compile: identical rank sets, genuinely different declared types.
    let parent = compile_through_modules("struct Row { a: int } 1;");
    let fragment = compile_through_modules("struct Row { b: string } 2;");
    let error = parent
        .program
        .append_fragment(
            fragment.program,
            fragment.locals,
            Some("realm"),
            &FragmentBudget::default(),
        )
        .expect_err("declared-name drift must fail closed");
    assert!(
        matches!(&error, AppendError::NamedStructConflict(name) if name.as_ref() == "Row"),
        "the error names the declared type, got {error:?}"
    );
    assert!(format!("{error}").contains("Row"));

    // Same rule for injected (index-None) decls.
    let parent = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::Int)]);
    let fragment = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::String)]);
    let error = parent
        .append_fragment(fragment, 0, Some("realm"), &FragmentBudget::default())
        .expect_err("drift must fail closed");
    assert!(matches!(&error, AppendError::NamedStructConflict(name) if name.as_ref() == "Row"));
}

#[test]
fn append_keeps_same_shape_different_declared_names_distinct() {
    // Parent `struct Alpha { a: int }`, fragment `struct Row { a: int }`:
    // body-identical, declared-name-distinct ⇒ never unified.
    let parent = compile_through_modules("struct Alpha { a: int } 1;");
    let fragment = compile_through_modules("struct Row { a: int } 2;");
    let merged = parent
        .program
        .append_fragment(
            fragment.program,
            fragment.locals,
            Some("realm"),
            &FragmentBudget::default(),
        )
        .expect("distinct declared names must not conflict");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    assert!(decls.contains_key("__guest_type_m0_s0"));
    assert!(decls.contains_key("__guest_type_append_e1_s0"));
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_m0_s0"],
        "Alpha"
    );
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_append_e1_s0"],
        "Row"
    );
}

#[test]
fn append_resolves_ambiguous_parent_candidates_by_normalized_body() {
    // The declared name is not module-qualified: two parent modules may declare
    // distinct types under one spelling. It is "ambiguous" only parent-side, and
    // same-name + unequal is NOT automatically drift at the seam.
    let parent = injected_guest_program(&[
        ("__guest_type_m1_s0", "Row", TypeSchema::Int),
        ("__guest_type_m2_s0", "Row", TypeSchema::String),
    ]);
    let matching = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::Int)]);
    let merged = parent
        .clone()
        .append_fragment(matching, 0, Some("realm"), &FragmentBudget::default())
        .expect("the equal candidate resolves");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    assert_eq!(decls["__guest_type_m1_s0"].body_schema, TypeSchema::Int);
    assert_eq!(decls["__guest_type_m2_s0"].body_schema, TypeSchema::String);
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_m1_s0"],
        "Row"
    );

    let drifting = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::Bool)]);
    let error = parent
        .append_fragment(drifting, 0, Some("realm"), &FragmentBudget::default())
        .expect_err("no candidate matches the fragment body");
    assert!(matches!(&error, AppendError::NamedStructConflict(name) if name.as_ref() == "Row"));
}

#[test]
fn append_unifies_recursive_named_type() {
    // Node { next: Option<Node> } at shifted ranks: recursion lives in the
    // name graph, the schema is a finite tree.
    let parent = injected_guest_program(&[
        ("__guest_type_m0_s0", "Alpha", TypeSchema::Int),
        (
            "__guest_type_m0_s1",
            "Node",
            TypeSchema::Option(Box::new(TypeSchema::Named(
                "__guest_type_m0_s1".into(),
                Vec::new(),
            ))),
        ),
    ]);
    let fragment = injected_guest_program(&[(
        "__guest_type_m0_s0",
        "Node",
        TypeSchema::Option(Box::new(TypeSchema::Named(
            "__guest_type_m0_s0".into(),
            Vec::new(),
        ))),
    )]);
    let merged = parent
        .append_fragment(fragment, 0, Some("realm"), &FragmentBudget::default())
        .expect("recursive unify");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    let body = &decls["__guest_type_m0_s1"].body_schema;
    assert_eq!(
        body,
        &TypeSchema::Option(Box::new(TypeSchema::Named(
            "__guest_type_m0_s1".into(),
            Vec::new(),
        )))
    );
    let resolved = resolve_named_struct_body(&HashMap::new(), decls, "__guest_type_m0_s1", &[])
        .expect("self-referential body resolves");
    assert_eq!(&resolved, body);
    assert_provenance_matches_decls(&merged.program);
}

#[test]
fn append_rewrites_nested_named_references_in_decl_body() {
    // Parent: Aaa -> s0, Inner -> s1, Outer { i: Inner } -> s2.
    // Fragment: Inner -> s0, Outer { i: Inner } -> s1 (shifted by one).
    let parent = compile_through_modules(
        "struct Aaa { z: int } struct Inner { a: int } struct Outer { i: Inner } 1;",
    );
    let fragment = compile_through_modules("struct Inner { a: int } struct Outer { i: Inner } 2;");
    let merged = parent
        .program
        .append_fragment(
            fragment.program,
            fragment.locals,
            Some("realm"),
            &FragmentBudget::default(),
        )
        .expect("nested declared types unify");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 3);
    // The fragment's stale `Inner` rank was s0, which is the parent's Aaa.
    for (key, decl) in decls {
        assert!(
            !format!("{:?}", decl.body_schema).contains("__guest_type_m0_s0"),
            "{key} body still names the fragment rank"
        );
    }
    assert_eq!(
        decls["__guest_type_m0_s2"],
        parent.program.named_struct_decls()["__guest_type_m0_s2"]
    );
}

#[test]
fn append_rewrites_prototype_and_cleanup_schemas() {
    let parent = injected_guest_program(&[
        ("__guest_type_m0_s0", "Alpha", TypeSchema::Int),
        ("__guest_type_m0_s1", "Row", TypeSchema::Int),
    ]);
    let mut fragment = injected_guest_program(&[
        ("__guest_type_m0_s0", "Row", TypeSchema::Int),
        ("__guest_type_m0_s1", "Alpha", TypeSchema::Int),
    ]);
    fragment = fragment.with_callable_metadata(
        vec![ScriptFunction {
            entry_ip: 0,
            end_ip: 1,
        }],
        vec![CallablePrototype {
            kind: CallableKind::FunctionItem,
            target: crate::CallableTarget::ScriptFunction(0),
            arity: 0,
            frame_local_count: 0,
            parameter_slots: Vec::new(),
            capture_source_slots: Vec::new(),
            capture_slots: Vec::new(),
            capture_modes: Vec::new(),
            self_slot: None,
            schema: Some(TypeSchema::Named("__guest_type_m0_s0".into(), Vec::new())),
        }],
        Vec::new(),
        Vec::new(),
    );
    fragment.ret_cleanups = vec![RetCleanupPlan {
        site: 0,
        locals: vec![RetCleanupLocal {
            slot: 0,
            schema: TypeSchema::Named("__guest_type_m0_s0".into(), Vec::new()),
        }],
    }];

    let merged = parent
        .append_fragment(fragment, 0, Some("realm"), &FragmentBudget::default())
        .expect("prototype/cleanup rewrite");
    assert_eq!(
        merged.program.callable_prototypes[0].schema,
        Some(TypeSchema::Named("__guest_type_m0_s1".into(), Vec::new())),
        "function signatures follow the unified Row key"
    );
    assert_eq!(
        merged.program.ret_cleanups[0].locals[0].schema,
        TypeSchema::Named("__guest_type_m0_s1".into(), Vec::new()),
        "cleanup schemas follow the unified Row key"
    );
}

#[test]
fn append_without_provenance_keeps_the_conflict_rule() {
    let parent = legacy_guest_program(&[("__guest_type_m0_s0", TypeSchema::Int)]);
    let equal = legacy_guest_program(&[("__guest_type_m0_s0", TypeSchema::Int)]);
    let merged = parent
        .append_fragment(equal, 0, None, &FragmentBudget::default())
        .expect("equal legacy bodies dedupe");
    assert_eq!(merged.program.named_struct_decls().len(), 1);
    assert!(merged.program.guest_type_declared_names().is_empty());

    let drifted = legacy_guest_program(&[("__guest_type_m0_s0", TypeSchema::String)]);
    let error = parent
        .append_fragment(drifted, 0, None, &FragmentBudget::default())
        .expect_err("legacy unequal bodies still fail closed");
    assert!(
        matches!(&error, AppendError::NamedStructConflict(name) if name.as_ref() == "__guest_type_m0_s0")
    );
}

#[test]
fn appended_guest_type_names_use_the_un_mintable_prefix() {
    let parent = injected_guest_program(&[("__guest_type_m0_s0", "Alpha", TypeSchema::Int)]);
    let fragment = injected_guest_program(&[("__guest_type_m0_s0", "Row", TypeSchema::Int)]);
    let first = parent
        .clone()
        .append_fragment(fragment.clone(), 0, Some("a"), &FragmentBudget::default())
        .expect("first append");
    let second = parent
        .append_fragment(fragment, 0, Some("b"), &FragmentBudget::default())
        .expect("identical second append");
    for merged in [&first, &second] {
        assert!(
            merged
                .program
                .named_struct_decls()
                .contains_key("__guest_type_append_e1_s0")
        );
    }
    assert_eq!(
        first.program.named_struct_decls(),
        second.program.named_struct_decls(),
        "fresh names are deterministic across identical appends"
    );

    // A further append of a different re-keyed type mints the next entry
    // ordinal; the family stays strictly ordered.
    let third = injected_guest_program(&[("__guest_type_m0_s0", "Other", TypeSchema::Int)]);
    let merged = first
        .program
        .append_fragment(third, 0, Some("c"), &FragmentBudget::default())
        .expect("third append");
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_append_e2_s0"],
        "Other"
    );
}

#[test]
fn append_unifies_compiled_declared_types_across_shifted_ranks() {
    // The measured realm shape: same declared type at different ranks.
    let parent = compile_through_modules("struct Alpha { a: int } struct Row { a: int } 1;");
    let fragment = compile_through_modules("struct Row { a: int } 2;");
    assert_eq!(
        parent.program.guest_type_declared_names().len(),
        2,
        "compiled programs retain declared-name provenance"
    );
    let merged = parent
        .program
        .append_fragment(
            fragment.program,
            fragment.locals,
            Some("realm"),
            &FragmentBudget::default(),
        )
        .expect("shifted ranks now merge");
    let decls = merged.program.named_struct_decls();
    assert_eq!(decls.len(), 2);
    assert!(
        decls.contains_key("__guest_type_m0_s1"),
        "parent Row key kept"
    );
    assert_eq!(
        decls["__guest_type_m0_s0"],
        parent.program.named_struct_decls()["__guest_type_m0_s0"],
        "m0_s0 still is the parent's Alpha, untouched by the fragment's Row rank"
    );
    assert_eq!(
        merged.program.guest_type_declared_names()["__guest_type_m0_s1"],
        "Row"
    );
    assert!(
        !decls
            .keys()
            .any(|key| key.starts_with("__guest_type_append_"))
    );
    assert_provenance_matches_decls(&merged.program);
}

// ---------------------------------------------------------------------------
// Import adoption: append-time host-import dedupe by name
// ---------------------------------------------------------------------------

struct ConstantIntHost(Value);

impl HostFunction for ConstantIntHost {
    fn call(&mut self, _vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
        Ok(CallOutcome::Return(CallReturn::one(self.0.clone())))
    }
}

fn int_import(name: &str) -> HostImport {
    HostImport {
        name: name.to_owned(),
        arity: 0,
        return_type: ValueType::Int,
    }
}

/// A VM bound the way frontends bind: one `HostFunctionRegistry` plan over the
/// program's imports, registered positionally (`host_function_symbols` stays
/// empty).
fn registry_bound_vm(names: &[&str]) -> Vm {
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    let imports = names
        .iter()
        .map(|name| int_import(name))
        .collect::<Vec<_>>();
    let mut registry = HostFunctionRegistry::new();
    for (value, name) in names.iter().enumerate() {
        registry.register(*name, 0, move || {
            Box::new(ConstantIntHost(Value::Int(value as i64)))
        });
    }
    let mut vm = Vm::new(Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        imports,
        None,
    ));
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    vm
}

#[test]
fn fragment_append_adopts_parent_imports_by_name() {
    let mut vm = registry_bound_vm(&["frag::alpha", "frag::beta"]);
    assert_eq!(vm.program.imports.len(), 2);
    assert!(
        vm.host.host_function_symbols.is_empty(),
        "plan binding registers positionally"
    );
    let parent_imports = vm.program.imports.clone();

    // The fragment names only imports the parent already declares.
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.call(1, 0);
    code.add();
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::alpha"), int_import("frag::beta")],
        None,
    );
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("dup"), &budget)
        .expect("append");
    assert_eq!(
        appended.program.imports, parent_imports,
        "every fragment import is adopted by name"
    );
    let entry = vm.install_appended_program(appended).expect("install");
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("a same-VM fragment run resolves adopted slots");
    assert_eq!(value, Value::Int(1), "alpha + beta with alpha=0, beta=1");
}

#[test]
fn fragment_append_adopts_and_extends_mixed_imports() {
    // A registry that knows all three names, but the parent imports only two.
    let parent_program = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
        .with_local_count(0)
    };
    let mut registry = HostFunctionRegistry::new();
    for (value, name) in ["frag::alpha", "frag::beta", "frag::gamma"]
        .iter()
        .enumerate()
    {
        registry.register(*name, 0, move || {
            Box::new(ConstantIntHost(Value::Int(value as i64)))
        });
    }
    let mut vm = Vm::new(parent_program);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert_eq!(vm.program.imports.len(), 2);
    assert_eq!(vm.host.host_functions.len(), 2);
    assert!(vm.host.host_function_symbols.is_empty());

    // alpha is a duplicate, gamma is new.
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.call(1, 0);
    code.add();
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::alpha"), int_import("frag::gamma")],
        None,
    );
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("mixed"), &budget)
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports,
        vec![
            int_import("frag::alpha"),
            int_import("frag::beta"),
            int_import("frag::gamma"),
        ],
        "alpha adopts slot 0 and gamma is appended at slot 2"
    );
    assert!(
        merged.host_import_schemas().is_empty(),
        "legacy programs keep the empty schema table"
    );
    let entry = vm.install_appended_program(appended).expect("install");
    assert_eq!(
        vm.host.host_functions.len(),
        2,
        "installing alone registers nothing"
    );
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the retained registry binds the appended slot");
    assert_eq!(
        value,
        Value::Int(2),
        "alpha was reused (0) and gamma was bound from the registry (2)"
    );
    assert_eq!(
        vm.host.host_functions.len(),
        3,
        "one new positional slot was registered"
    );
}

#[test]
fn fragment_adopted_import_relocates_calls_and_host_import_targets() {
    // Parent: alpha at slot 0, beta at slot 1.
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
    };
    // Fragment declares only beta and both calls it and targets it through a
    // prototype, so both relocation paths must land on slot 1.
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::beta")],
        None,
    )
    .with_callable_metadata(
        Vec::new(),
        vec![CallablePrototype {
            kind: CallableKind::FunctionItem,
            target: CallableTarget::HostImport(0),
            arity: 0,
            frame_local_count: 0,
            parameter_slots: Vec::new(),
            capture_source_slots: Vec::new(),
            capture_slots: Vec::new(),
            capture_modes: Vec::new(),
            self_slot: None,
            schema: None,
        }],
        vec![FunctionRegion {
            start_ip: 0,
            end_ip: 5,
            prototype_id: None,
        }],
        Vec::new(),
    );
    let appended = parent
        .append_fragment(fragment, 0, Some("adopt"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports, parent.imports,
        "beta adopts the parent slot"
    );
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[0].0, OpCode::Call as u8);
    assert_eq!(ops[0].1[0], 1, "the Call operand names the adopted slot");
    assert_eq!(
        merged.callable_prototypes[parent.callable_prototypes.len()].target,
        CallableTarget::HostImport(1),
        "the prototype target names the adopted slot"
    );
}

#[test]
fn fragment_append_keeps_schema_alignment_for_adopted_imports() {
    let catalog = catalog();
    let alpha_schema = crate::catalog_import_schemas(&catalog, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let beta_schema = crate::catalog_import_schemas(&catalog, "frag::beta")
        .into_iter()
        .next()
        .expect("beta schema");
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(alpha_schema.clone()), Some(beta_schema)])
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(alpha_schema)])
    };
    let appended = parent
        .append_fragment(fragment, 0, Some("schema"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(merged.imports, parent.imports);
    assert_eq!(
        merged.host_import_schemas().len(),
        merged.imports.len(),
        "the schema table stays aligned with the import table"
    );
    assert!(merged.host_import_schemas().iter().all(Option::is_some));
}

#[test]
fn fragment_append_upgrades_legacy_identity_from_the_fragment_schema() {
    let catalog = catalog();
    let alpha_schema = crate::catalog_import_schemas(&catalog, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    // Parent is a legacy program: imports, no schema table.
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(alpha_schema.clone())])
    };
    let appended = parent
        .append_fragment(fragment, 0, Some("upgrade"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(merged.imports, parent.imports, "the slot is adopted");
    assert_eq!(
        merged.host_import_schemas(),
        &[Some(alpha_schema)],
        "the fragment's full identity is stitched onto the legacy slot"
    );
}

#[test]
fn fragment_append_legacy_empty_schemas_stay_empty() {
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
    };
    let appended = parent
        .append_fragment(fragment, 0, Some("legacy"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(merged.imports, parent.imports);
    assert!(
        merged.host_import_schemas().is_empty(),
        "two legacy sides keep the empty legacy representation"
    );
}

#[test]
fn fragment_append_repeatedly_adopts_without_table_growth() {
    let mut vm = registry_bound_vm(&["frag::alpha", "frag::beta"]);
    let fragment = || {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.call(1, 0);
        code.add();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
    };
    let budget = vm.fragment_budget();
    let first = vm
        .program
        .append_fragment(fragment(), 0, Some("first"), &budget)
        .expect("first append");
    assert_eq!(first.program.imports.len(), 2);
    let first_entry = vm.install_appended_program(first).expect("install first");
    let value = vm
        .call_fragment_entry(first_entry.prototype_id, &[])
        .expect("first run");
    assert_eq!(value, Value::Int(1));

    // The second append adopts against the *merged* table as well.
    let budget = vm.fragment_budget();
    let second = vm
        .program
        .append_fragment(fragment(), 0, Some("second"), &budget)
        .expect("second append");
    assert_eq!(
        second.program.imports.len(),
        2,
        "a repeated append grows nothing"
    );
    let second_entry = vm.install_appended_program(second).expect("install second");
    let value = vm
        .call_fragment_entry(second_entry.prototype_id, &[])
        .expect("second run");
    assert_eq!(value, Value::Int(1));
    assert_eq!(vm.host.host_functions.len(), 2);
}

#[test]
fn fragment_append_keeps_distinct_slots_for_same_name_different_arity() {
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![HostImport {
                name: "frag::over".to_owned(),
                arity: 0,
                return_type: ValueType::Int,
            }],
            None,
        )
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![HostImport {
                name: "frag::over".to_owned(),
                arity: 1,
                return_type: ValueType::Int,
            }],
            None,
        )
    };
    let appended = parent
        .append_fragment(fragment, 0, Some("overload"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports.len(),
        2,
        "a same-named arity overload keeps its own slot"
    );
    assert_eq!(merged.imports[1].arity, 1);
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[0].1[0], 1, "the fragment call targets the new slot");
}

#[test]
fn fragment_reentrant_entry_resolves_adopted_imports_on_a_bound_vm() {
    // The measured frontend shape: a plan-bound, positionally registered VM
    // (empty `host_function_symbols`) whose host dispatch appends a fragment
    // that only names already-imported hosts.
    struct AppendRawAndRunHost;
    impl HostFunction for AppendRawAndRunHost {
        fn call(&mut self, vm: &mut Vm, _args: &[Value]) -> VmResult<CallOutcome> {
            let mut code = BytecodeBuilder::new();
            code.call(0, 0);
            code.call(1, 0);
            code.mul();
            code.ret();
            let fragment = Program::with_imports_and_debug(
                Vec::new(),
                code.finish(),
                vec![int_import("frag::alpha"), int_import("frag::beta")],
                None,
            )
            .with_local_count(0);
            let budget = vm.fragment_budget();
            let appended = vm
                .program
                .append_fragment(fragment, 0, Some("eval"), &budget)
                .map_err(|error| fragment_frame_error(FragmentError::Append(error)))?;
            let entry = vm
                .install_appended_program(appended)
                .map_err(fragment_frame_error)?;
            let value = vm.call_fragment_entry(entry.prototype_id, &[])?;
            Ok(CallOutcome::Return(CallReturn::one(value)))
        }
    }

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![
                int_import("test::eval_once"),
                int_import("frag::alpha"),
                int_import("frag::beta"),
            ],
            None,
        )
    };
    let mut registry = HostFunctionRegistry::new();
    registry.register("frag::alpha", 0, || {
        Box::new(ConstantIntHost(Value::Int(10)))
    });
    registry.register("frag::beta", 0, || Box::new(ConstantIntHost(Value::Int(7))));
    registry.register("test::eval_once", 0, || Box::new(AppendRawAndRunHost));
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert!(vm.host.host_function_symbols.is_empty());
    assert_eq!(vm.run().expect("mid-run fragment entry"), VmStatus::Halted);
    assert_eq!(vm.program.imports.len(), 3, "nothing was duplicated");
    assert_eq!(vm.stack(), &[Value::Int(70)]);
    assert_eq!(vm.host.host_functions.len(), 3);
}

#[test]
fn fragment_append_keeps_distinct_slots_for_same_name_different_schema() {
    // Two catalog overloads of one name with the same arity: a fragment that
    // imports the other identity than the parent keeps a distinct slot.
    let mut builder = crate::HostApiBuilder::new();
    builder.function(crate::HostFunctionSchema::with_return(
        "frag::over",
        vec![crate::HostParamSchema::value(
            "x",
            crate::HostTypeSchema::Int,
        )],
        crate::HostTypeSchema::Int,
    ));
    builder.function(crate::HostFunctionSchema::with_return(
        "frag::over",
        vec![crate::HostParamSchema::value(
            "x",
            crate::HostTypeSchema::String,
        )],
        crate::HostTypeSchema::Int,
    ));
    let catalog = std::sync::Arc::new(builder.build().expect("overload catalog"));
    let overloads = crate::catalog_import_schemas(&catalog, "frag::over");
    assert_eq!(overloads.len(), 2, "two distinct signatures");
    let int_identity = overloads
        .iter()
        .find(|schema| schema.params[0].schema == crate::HostTypeSchema::Int)
        .cloned()
        .expect("int overload");
    let string_identity = overloads
        .iter()
        .find(|schema| schema.params[0].schema == crate::HostTypeSchema::String)
        .cloned()
        .expect("string overload");
    let arity = u8::try_from(int_identity.params.len()).expect("arity");

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![HostImport {
                name: "frag::over".to_owned(),
                arity,
                return_type: ValueType::Int,
            }],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(int_identity)])
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![HostImport {
                name: "frag::over".to_owned(),
                arity,
                return_type: ValueType::Int,
            }],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(string_identity.clone())])
    };
    let appended = parent
        .append_fragment(fragment, 0, Some("overload"), &FragmentBudget::default())
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports.len(),
        2,
        "a different catalog identity keeps its own slot"
    );
    assert_eq!(
        merged.host_import_schemas(),
        &[
            merged.host_import_schemas()[0].clone(),
            Some(string_identity)
        ],
        "each slot keeps its own identity"
    );
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[0].1[0], 1, "the call targets the appended slot");
}

#[test]
fn fragment_append_rejects_ambiguous_schema_less_adoption() {
    // Two catalog overloads of one name with the same arity and return type.
    // A schema-less fragment import is compatible with both, so the merge must
    // fail closed instead of relocating its Call onto the first slot.
    let mut builder = crate::HostApiBuilder::new();
    for param in [crate::HostTypeSchema::Int, crate::HostTypeSchema::String] {
        builder.function(crate::HostFunctionSchema::with_return(
            "frag::over",
            vec![crate::HostParamSchema::value("x", param)],
            crate::HostTypeSchema::Int,
        ));
    }
    let catalog = std::sync::Arc::new(builder.build().expect("overload catalog"));
    let overloads = crate::catalog_import_schemas(&catalog, "frag::over");
    assert_eq!(overloads.len(), 2, "two distinct signatures");
    let int_identity = overloads
        .iter()
        .find(|schema| schema.params[0].schema == crate::HostTypeSchema::Int)
        .cloned()
        .expect("int overload");
    let string_identity = overloads
        .iter()
        .find(|schema| schema.params[0].schema == crate::HostTypeSchema::String)
        .cloned()
        .expect("string overload");
    let arity = u8::try_from(int_identity.params.len()).expect("arity");
    let import = || HostImport {
        name: "frag::over".to_owned(),
        arity,
        return_type: ValueType::Int,
    };
    let parent = |schemas: Vec<Option<crate::HostImportSchema>>| {
        let imports = vec![import(); schemas.len()];
        Program::with_imports_and_debug(Vec::new(), vec![OpCode::Ret as u8], imports, None)
            .with_optional_host_import_schemas(schemas)
    };
    let fragment = || {
        let mut code = BytecodeBuilder::new();
        code.ldc(0);
        code.call(0, arity);
        code.ret();
        Program::with_imports_and_debug(vec![Value::Int(1)], code.finish(), vec![import()], None)
    };

    let error = parent(vec![Some(int_identity.clone()), Some(string_identity)])
        .append_fragment(fragment(), 0, Some("ambiguous"), &FragmentBudget::default())
        .expect_err("a schema-less import against two typed candidates must fail closed");
    assert_eq!(
        error,
        AppendError::AmbiguousHostImport {
            name: "frag::over".into(),
            candidates: 2,
        }
    );
    assert!(
        error
            .to_string()
            .contains("matches 2 merged import identities"),
        "the ambiguity error names the candidate count: {error}"
    );

    // A unique typed candidate stays adoptable: no full schema is required
    // when the missing side is unambiguous.
    let appended = parent(vec![Some(int_identity)])
        .append_fragment(fragment(), 0, Some("unique"), &FragmentBudget::default())
        .expect("a unique typed candidate is adopted");
    let merged = &appended.program;
    assert_eq!(merged.imports.len(), 1, "the unique candidate is adopted");
    assert!(merged.host_import_schemas()[0].is_some());
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[1].1[0], 0, "the Call targets the adopted slot");
}

#[test]
fn fragment_append_upgrades_legacy_import_and_grows_table_in_one_bind() {
    // A registry that bound the parent by name (no catalog schema for that
    // identity) sees one append that both upgrades the legacy slot with a full
    // schema and appends a new import. Extension binding must plan only the
    // suffix: re-planning the upgraded prefix would resolve it through
    // `catalog_by_schema` and report the already-bound import unbound.
    let catalog = catalog();
    let alpha_schema = crate::catalog_import_schemas(&catalog, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
    };
    let mut registry = HostFunctionRegistry::new();
    registry.register("frag::alpha", 0, || {
        Box::new(ConstantIntHost(Value::Int(10)))
    });
    registry.register("frag::gamma", 0, || {
        Box::new(ConstantIntHost(Value::Int(20)))
    });
    registry.register("frag::delta", 0, || {
        Box::new(ConstantIntHost(Value::Int(30)))
    });
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert_eq!(vm.host.host_functions.len(), 1);
    assert!(vm.host.host_function_schemas[0].is_none());

    // Fragment: alpha carries its full identity (upgrading the legacy slot),
    // gamma is new (the table grows).
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.call(1, 0);
    code.add();
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::alpha"), int_import("frag::gamma")],
        None,
    )
    .with_optional_host_import_schemas(vec![Some(alpha_schema.clone()), None]);
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("upgrade-and-grow"), &budget)
        .expect("append");
    assert_eq!(appended.program.imports.len(), 2, "gamma is appended");
    assert_eq!(
        appended.program.host_import_schemas(),
        &[Some(alpha_schema), None],
        "alpha's legacy slot is upgraded in place"
    );
    let entry = vm.install_appended_program(appended).expect("install");
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the retained registry binds only the appended suffix");
    assert_eq!(value, Value::Int(30), "alpha stays bound (10) + gamma (20)");
    assert_eq!(
        vm.host.host_functions.len(),
        2,
        "only the appended import registered a new slot"
    );
    assert!(
        vm.host.host_function_schemas[0].is_none(),
        "the upgraded program-side schema never re-plans the bound legacy slot"
    );

    // A later append composes with the advanced prefix.
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::delta")],
        None,
    );
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("later"), &budget)
        .expect("later append");
    let entry = vm
        .install_appended_program(appended)
        .expect("install later");
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the second extension plans only its own suffix");
    assert_eq!(value, Value::Int(30));
    assert_eq!(vm.host.host_functions.len(), 3);
}

#[test]
fn fragment_append_adopts_import_across_catalog_fingerprint_change() {
    // A fragment compiled against an eval-extended catalog carries an
    // unchanged import structure with a different catalog-wide fingerprint.
    // Comparing full schemas (fingerprint included) appended a duplicate slot;
    // the merge adopts the parent slot on structural identity instead.
    let base = catalog();
    let extended = catalog_with(&["frag::eval_probe"]);
    assert_ne!(
        base.fingerprint(),
        extended.fingerprint(),
        "the eval extension changes the catalog fingerprint"
    );
    let alpha_base = crate::catalog_import_schemas(&base, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let alpha_extended = crate::catalog_import_schemas(&extended, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    assert_ne!(
        alpha_base, alpha_extended,
        "the fingerprint is part of full schema equality"
    );
    assert!(
        alpha_base.structurally_eq(&alpha_extended),
        "the import structure is unchanged"
    );

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        import_program(
            code.finish(),
            Vec::new(),
            "frag::alpha",
            Some(alpha_base.clone()),
        )
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        import_program(
            code.finish(),
            Vec::new(),
            "frag::alpha",
            Some(alpha_extended),
        )
    };
    let appended = parent
        .append_fragment(
            fragment,
            0,
            Some("fingerprint-adoption"),
            &FragmentBudget::default(),
        )
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports.len(),
        1,
        "the eval-extended fragment adopts the parent slot instead of duplicating it"
    );
    assert_eq!(
        merged.host_import_schemas(),
        &[Some(alpha_base)],
        "the adopted slot keeps the parent's bound identity, not the fragment's fingerprint"
    );
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[0].1[0], 0, "the Call targets the adopted slot");
}

#[test]
fn fragment_append_adopts_across_fingerprint_and_binds_the_parent_registry() {
    // Measured blocker: the parent was compiled and bound against the base
    // catalog, the fragment against the eval-extended catalog. The duplicate
    // slot it used to append could not resolve through `catalog_by_schema`
    // (fingerprint mismatch) and the run failed `UnboundImport`.
    let base = catalog();
    let extended = catalog_with(&["frag::eval_probe"]);
    let alpha_base = crate::catalog_import_schemas(&base, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let alpha_extended = crate::catalog_import_schemas(&extended, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        import_program(
            code.finish(),
            Vec::new(),
            "frag::alpha",
            Some(alpha_base.clone()),
        )
    };
    let mut registry = HostFunctionRegistry::new();
    registry
        .register_catalog(alpha_base, || Box::new(ConstantIntHost(Value::Int(11))))
        .expect("catalog registration");
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert_eq!(vm.run().expect("parent run"), VmStatus::Halted);
    assert_eq!(vm.stack(), &[Value::Int(11)]);

    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        import_program(
            code.finish(),
            Vec::new(),
            "frag::alpha",
            Some(alpha_extended),
        )
    };
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("fingerprint-adoption"), &budget)
        .expect("append");
    assert_eq!(appended.program.imports.len(), 1, "no duplicate import");
    let entry = vm
        .install_appended_program(appended)
        .expect("the retained parent registry binds the adopted slot");
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the adopted slot resolves against the parent catalog");
    assert_eq!(value, Value::Int(11));
    assert_eq!(
        vm.host.host_functions.len(),
        1,
        "adoption never registers a duplicate host slot"
    );
}

#[test]
fn fragment_append_does_not_adopt_a_different_parameter_schema() {
    // Structural identity still discriminates: same name, arity and return
    // type but a different parameter value type keeps its own slot.
    let shape_catalog = |param: crate::HostTypeSchema| {
        let mut builder = crate::HostApiBuilder::new();
        builder.function(crate::HostFunctionSchema::with_return(
            "frag::shape",
            vec![crate::HostParamSchema::value("x", param)],
            crate::HostTypeSchema::Int,
        ));
        std::sync::Arc::new(builder.build().expect("shape catalog"))
    };
    let int_schema =
        crate::catalog_import_schemas(&shape_catalog(crate::HostTypeSchema::Int), "frag::shape")
            .into_iter()
            .next()
            .expect("int schema");
    let string_schema =
        crate::catalog_import_schemas(&shape_catalog(crate::HostTypeSchema::String), "frag::shape")
            .into_iter()
            .next()
            .expect("string schema");
    assert!(
        !int_schema.structurally_eq(&string_schema),
        "a different parameter value type is a different identity"
    );

    let import = || HostImport {
        name: "frag::shape".to_owned(),
        arity: 1,
        return_type: ValueType::Int,
    };
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(Vec::new(), code.finish(), vec![import()], None)
            .with_optional_host_import_schemas(vec![Some(int_schema.clone())])
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.ldc(0);
        code.call(0, 1);
        code.ret();
        Program::with_imports_and_debug(vec![Value::Int(1)], code.finish(), vec![import()], None)
            .with_optional_host_import_schemas(vec![Some(string_schema.clone())])
    };
    let appended = parent
        .append_fragment(
            fragment,
            0,
            Some("shape-mismatch"),
            &FragmentBudget::default(),
        )
        .expect("append");
    let merged = &appended.program;
    assert_eq!(
        merged.imports.len(),
        2,
        "a different parameter schema is never adopted"
    );
    assert_eq!(
        merged.host_import_schemas()[1],
        Some(string_schema.clone()),
        "the appended slot keeps the fragment's identity"
    );
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[1].1[0], 1, "the Call targets the appended slot");

    // With both typed candidates present, the fragment's own schema still
    // adopts exactly the matching overload.
    let parent_both = {
        let mut code = BytecodeBuilder::new();
        code.ret();
        Program::with_imports_and_debug(Vec::new(), code.finish(), vec![import(), import()], None)
            .with_optional_host_import_schemas(vec![
                Some(int_schema.clone()),
                Some(string_schema.clone()),
            ])
    };
    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.ldc(0);
        code.call(0, 1);
        code.ret();
        Program::with_imports_and_debug(vec![Value::Int(1)], code.finish(), vec![import()], None)
            .with_optional_host_import_schemas(vec![Some(int_schema)])
    };
    let appended = parent_both
        .append_fragment(
            fragment,
            0,
            Some("shape-overload"),
            &FragmentBudget::default(),
        )
        .expect("append");
    let merged = &appended.program;
    assert_eq!(merged.imports.len(), 2, "no slot is appended");
    let ops = decoded_operands(merged, appended.entry.code.clone());
    assert_eq!(ops[1].1[0], 0, "the Call adopts the matching int slot");
}

#[test]
fn fragment_append_still_appends_a_genuinely_new_import_and_fails_unbound() {
    // Fingerprint-insensitive adoption must not absorb a real new import: it
    // still appends its own slot, and binding it against a registry that only
    // knows the base catalog still fails closed `UnboundImport`.
    let base = catalog();
    let extended = catalog_with(&["frag::eval_probe"]);
    let alpha_base = crate::catalog_import_schemas(&base, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let alpha_extended = crate::catalog_import_schemas(&extended, "frag::alpha")
        .into_iter()
        .next()
        .expect("alpha schema");
    let probe_schema = crate::catalog_import_schemas(&extended, "frag::eval_probe")
        .into_iter()
        .next()
        .expect("probe schema");

    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        import_program(
            code.finish(),
            Vec::new(),
            "frag::alpha",
            Some(alpha_base.clone()),
        )
    };
    let mut registry = HostFunctionRegistry::new();
    registry
        .register_catalog(alpha_base, || Box::new(ConstantIntHost(Value::Int(20))))
        .expect("catalog registration");
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");

    let fragment = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.call(1, 0);
        code.add();
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::eval_probe")],
            None,
        )
        .with_optional_host_import_schemas(vec![Some(alpha_extended), Some(probe_schema.clone())])
    };
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("new-import"), &budget)
        .expect("append");
    assert_eq!(
        appended.program.imports.len(),
        2,
        "the eval probe is genuinely new and still appends"
    );
    assert_eq!(
        appended.program.imports[0],
        int_import("frag::alpha"),
        "the shared import adopted the parent slot"
    );
    assert_eq!(
        appended.program.host_import_schemas()[1],
        Some(probe_schema),
        "the appended slot carries the fragment's full identity"
    );
    let entry = vm.install_appended_program(appended).expect("install");
    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("the base registry cannot bind the eval-only import");
    assert!(
        matches!(error, VmError::UnboundImport(ref name) if name == "frag::eval_probe"),
        "the new import fails closed as unbound: {error}"
    );
    assert_eq!(
        vm.host.host_functions.len(),
        1,
        "a failed suffix resolution must not partially register the prefix"
    );
}

#[test]
fn fragment_append_extension_keeps_embedder_slots_after_the_bound_prefix() {
    // The installed host table grew past the bound prefix because a host
    // handler/embedder registered another function directly. Extension must
    // keep that slot, register the new import strictly after it, and never
    // rebind the live import onto the embedder slot.
    let registry = {
        let mut registry = HostFunctionRegistry::new();
        for (value, name) in ["frag::alpha", "frag::beta", "frag::gamma"]
            .iter()
            .enumerate()
        {
            registry.register(*name, 0, move || {
                Box::new(ConstantIntHost(Value::Int(value as i64)))
            });
        }
        registry
    };
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
    };
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert_eq!(vm.host.host_functions.len(), 2);
    // A direct registration after the positional bind appends slot 2.
    vm.register_function(Box::new(ConstantIntHost(Value::Int(9))));
    assert_eq!(vm.host.host_functions.len(), 3);

    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::gamma")],
        None,
    );
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("after-embedder-slot"), &budget)
        .expect("append");
    let entry = vm.install_appended_program(appended).expect("install");
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the extension appends after the embedder slot");
    assert_eq!(
        value,
        Value::Int(2),
        "gamma resolves to its registry entry, not the embedder slot (9)"
    );
    assert_eq!(
        vm.host.host_functions.len(),
        4,
        "the new import registered strictly after the embedder slot"
    );
    assert_eq!(
        vm.host.resolved_calls,
        vec![0, 1, 3],
        "the bound prefix keeps its slots and the suffix resolves past the embedder slot"
    );
}

#[test]
fn fragment_append_extension_refuses_a_changed_program_prefix() {
    // The merged program's already-bound prefix no longer names the imports
    // this registry bound. Extension must not relabel live slots; it refuses.
    let registry = {
        let mut registry = HostFunctionRegistry::new();
        for (value, name) in ["frag::alpha", "frag::beta", "frag::gamma"]
            .iter()
            .enumerate()
        {
            registry.register(*name, 0, move || {
                Box::new(ConstantIntHost(Value::Int(value as i64)))
            });
        }
        registry
    };
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha"), int_import("frag::beta")],
            None,
        )
    };
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");

    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::gamma")],
        None,
    );
    let budget = vm.fragment_budget();
    let mut appended = vm
        .program
        .append_fragment(fragment, 0, Some("changed-prefix"), &budget)
        .expect("append");
    assert_eq!(appended.program.imports.len(), 3);
    // Simulate a merge that re-derived the bound prefix instead of appending:
    // slot 1 no longer names the import that registry bound there.
    appended.program.imports[1] = int_import("frag::gamma");
    let entry = vm.install_appended_program(appended).expect("install");
    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("a changed program prefix must not be rebound");
    assert!(
        error
            .to_string()
            .contains("no longer matches the bound host import prefix"),
        "the extension reports the changed prefix: {error}"
    );
    assert_eq!(vm.host.host_functions.len(), 2);
}

#[test]
fn fragment_append_extension_resolves_the_whole_suffix_before_registering() {
    // A multi-import append whose later new import is unbound must not leave a
    // half-registered host table behind: `extend_vm_bindings` resolves the
    // whole suffix first and only then registers. Otherwise the retry after the
    // registry learns the import treats the slot registered by the failed
    // attempt as embedder growth and registers the same import twice.
    let mut registry = HostFunctionRegistry::new();
    registry.register("frag::alpha", 0, || {
        Box::new(ConstantIntHost(Value::Int(10)))
    });
    registry.register("frag::gamma", 0, || {
        Box::new(ConstantIntHost(Value::Int(20)))
    });
    let parent = {
        let mut code = BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        Program::with_imports_and_debug(
            Vec::new(),
            code.finish(),
            vec![int_import("frag::alpha")],
            None,
        )
    };
    let mut vm = Vm::new(parent);
    registry.bind_vm_cached(&mut vm).expect("registry bind");
    assert_eq!(vm.host.host_functions.len(), 1);
    assert_eq!(vm.host.resolved_calls, vec![0]);

    // Both appended imports bind by name, so the append itself succeeds even
    // though the registry has no `frag::delta` entry yet.
    let mut code = BytecodeBuilder::new();
    code.call(0, 0);
    code.call(1, 0);
    code.add();
    code.ret();
    let fragment = Program::with_imports_and_debug(
        Vec::new(),
        code.finish(),
        vec![int_import("frag::gamma"), int_import("frag::delta")],
        None,
    );
    let budget = vm.fragment_budget();
    let appended = vm
        .program
        .append_fragment(fragment, 0, Some("partial-suffix"), &budget)
        .expect("append");
    assert_eq!(appended.program.imports.len(), 3);
    let entry = vm.install_appended_program(appended).expect("install");

    let error = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect_err("the unbound suffix import refuses the extension");
    assert!(
        matches!(error, VmError::UnboundImport(ref name) if name == "frag::delta"),
        "the extension reports the unbound suffix import: {error}"
    );
    assert_eq!(
        vm.host.host_functions.len(),
        1,
        "a failed suffix resolution must not register the earlier new import"
    );
    assert_eq!(
        vm.host.host_function_schemas.len(),
        1,
        "the installed schema table stays exactly the bound prefix"
    );
    assert_eq!(
        vm.host.resolved_calls,
        vec![0],
        "the bound prefix keeps its call cache"
    );
    assert!(
        vm.host.resolved_calls_dirty,
        "the suffix is still unresolved, so the next call must retry it"
    );

    // The retry after the registry binding learns the import plans the same
    // suffix once: no slot registered by the failed attempt survives.
    vm.host
        .bound_registry
        .as_mut()
        .expect("binding retained its registry")
        .register("frag::delta", 0, || {
            Box::new(ConstantIntHost(Value::Int(30)))
        });
    let value = vm
        .call_fragment_entry(entry.prototype_id, &[])
        .expect("the retry binds the whole suffix");
    assert_eq!(value, Value::Int(50), "gamma (20) + delta (30)");
    assert_eq!(
        vm.host.host_functions.len(),
        3,
        "alpha + gamma + delta, with no duplicated suffix slot"
    );
    assert_eq!(
        vm.host.resolved_calls,
        vec![0, 1, 2],
        "the retry resolves gamma and delta to fresh, adjacent slots"
    );
    assert!(!vm.host.resolved_calls_dirty);
}
