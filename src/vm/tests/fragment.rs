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
    let mut builder = crate::HostApiBuilder::new();
    builder.function(crate::HostFunctionSchema::with_return(
        "frag::alpha",
        Vec::new(),
        crate::HostTypeSchema::Int,
    ));
    builder.function(crate::HostFunctionSchema::with_return(
        "frag::beta",
        Vec::new(),
        crate::HostTypeSchema::Int,
    ));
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

    // A fragment host-call index that would collide with the builtin range
    // is rejected instead of being silently reinterpreted.
    let mut parent_code = BytecodeBuilder::new();
    parent_code.ret();
    let imports = (0..16)
        .map(|index| HostImport {
            name: format!("frag::import{index}"),
            arity: 0,
            return_type: ValueType::Int,
        })
        .collect::<Vec<_>>();
    let parent = Program::with_imports_and_debug(Vec::new(), parent_code.finish(), imports, None)
        .with_optional_host_import_schemas(vec![None; 16]);
    let mut fragment_code = BytecodeBuilder::new();
    fragment_code.call(0xFF80, 0);
    fragment_code.ret();
    let error = parent
        .append_fragment(
            Program::with_imports_and_debug(
                Vec::new(),
                fragment_code.finish(),
                vec![HostImport {
                    name: "frag::late".to_owned(),
                    arity: 0,
                    return_type: ValueType::Int,
                }],
                None,
            ),
            0,
            None,
            &FragmentBudget::default(),
        )
        .expect_err("collision must reject");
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
