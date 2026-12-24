use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

pub(crate) mod aot;
pub mod async_host;
mod callable_maintenance;
mod capture_origin;
pub use capture_origin::{
    CaptureCertificationStats, CaptureQueryError, CaptureRootState, CheckedResourceCapture,
    ResourceCaptureRoot,
};
mod capability;
pub mod diagnostics;
mod engine;
mod epoch;
pub mod execution_scope;
mod fuel;
mod host;
pub mod host_context;
pub mod host_extension;
mod host_runtime;
pub(crate) mod host_state;
mod instance;
pub mod invocation;
pub(crate) mod jit;
mod map_iter;
pub(crate) mod native;
pub mod operation;
pub mod program;
pub mod resource;
mod run_context;
pub mod runtime;
pub mod standard_composition;
pub(crate) mod standard_ops;
mod store;
mod superinstructions;
#[cfg(test)]
mod tests;
pub use self::aot::AotArtifactError;
use self::async_host::preserve_stream_cleanup;
pub use self::async_host::{CaptureAsyncHostContext, HostFuture, HostFutureOutput};
pub use self::callable_maintenance::{
    CallableIdentityMaintenanceConfig, CallableIdentityMaintenanceStats,
};
pub use self::capability::{CapabilityProfile, CapabilityProfileBuilder};
use self::engine::Engine;
pub use self::epoch::{EpochCheckpoint, EpochHandle};
use self::execution_scope::ExecutionScopeError;
pub use self::fuel::FuelCheckpoint;
pub use self::host::{
    CallOutcome, CallReturn, HostArgsFunction, HostAsyncBridge, HostAsyncOpTerminal,
    HostBindingPlan, HostFunction, HostFunctionRegistry, HostOpId, HostStackFunction,
    RegistrySchemaError, StaticHostArgsFunction, StaticHostFunction, StaticHostStackFunction,
};
use self::host::{HostCallExecOutcome, VmHostFunction};
pub use self::host_context::{
    HostContext, HostContextError, HostContextErrorKind, HostContextResult, HostModule,
    HostModule as HostModuleState,
};
pub use self::host_extension::{
    CatalogRegistrationError, CatalogSchemaSelection, HostExtension, HostImportParam,
    HostImportSchema, catalog_import_schemas, catalog_import_schemas_into,
    catalog_named_struct_schemas, register_catalog_function, register_catalog_static_function,
    register_host_extension, validate_catalog_import_schemas,
    validate_catalog_import_schemas_with_fingerprints,
};
use self::host_runtime::HostRuntime;
pub use self::host_state::{HostStateError, HostStateMut, HostStateRef};
use self::instance::{ExecutionFrame, FrameContinuation, Instance, QueuedCallable};
pub use self::invocation::{Invocation, InvocationError, InvocationItem, InvocationPoll};
use self::map_iter::MapIteratorState;
pub use self::resource::ResourceCloseReason;
use self::resource::{ResourceHandle, ResourceTable};
use self::run_context::{InterruptMode, RunContext};
pub use self::standard_composition::StandardSurfaceComposition;
pub use crate::bytecode::{
    AppendError, AppendedProgram, CallableTarget, CallableValue, FragmentBudget, FragmentEntry,
    HostImport, MAX_FRAME_LOCAL_COUNT, OpCode, Program, RootCallableBinding, Value, ValueType,
};
use crate::bytecode::{StableHasher, hash_value};
pub use crate::host_api::{
    HostState, HostStateLifetime, HostStateProvider, HostStateRequirement,
    HostStateRequirementError,
};
pub use store::{
    IntoScriptValue, QueuedScriptInvocation, ScriptArgs, ScriptCallback, ScriptResult, Store,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum NumericValue {
    Int(i64),
    Float(f64),
}

impl Value {
    pub(crate) fn as_int(&self) -> Result<i64, VmError> {
        match self {
            Value::Int(value) => Ok(*value),
            _ => Err(VmError::TypeMismatch("int")),
        }
    }

    fn as_numeric(&self) -> Result<NumericValue, VmError> {
        match self {
            Value::Int(value) => Ok(NumericValue::Int(*value)),
            Value::Float(value) => Ok(NumericValue::Float(*value)),
            _ => Err(VmError::TypeMismatch("number")),
        }
    }

    fn as_bool(&self) -> Result<bool, VmError> {
        match self {
            Value::Bool(value) => Ok(*value),
            _ => Err(VmError::TypeMismatch("bool")),
        }
    }
}

#[derive(Debug)]
pub enum VmError {
    StackUnderflow,
    TypeMismatch(&'static str),
    DivisionByZero,
    IntegerOverflow(&'static str),
    InvalidShift(i64),
    InvalidConstant(u32),
    InvalidLocal(u8),
    InvalidCall(u16),
    InvalidCallArity {
        import: String,
        expected: u8,
        got: u8,
    },
    InvalidFrameState(&'static str),
    /// A program requested more local slots than one runtime frame may own.
    FrameAllocationLimit {
        requested: usize,
        limit: usize,
    },
    InvalidCallable,

    InvalidCallablePrototype(u32),
    /// A JIT bridge received a callable prototype id outside the valid `u32`
    /// index range (e.g. a negative value). Carries the raw value so the
    /// error stays accurate instead of masquerading as a truncated id.
    InvalidCallablePrototypeId(i64),
    InvalidBranchTarget {
        target: usize,
    },
    CallableArityMismatch {
        prototype_id: u32,
        expected: u8,
        got: u8,
    },
    /// `CallScript` targeted a prototype whose capture layout requires a
    /// callable environment, which a static script call cannot supply.
    CallScriptRequiresEnvironment(u32),
    CallStackOverflow {
        limit: usize,
    },
    InvalidCallStackLimit(usize),
    UnboundImport(String),
    InvalidOpcode(u8),
    BytecodeBounds,
    HostError(String),
    JitNative(String),
    /// A structured failure from the execution scope (resource or operation
    /// registry state/close error), preserved for the modern resource and
    /// operation lifecycle.
    ExecutionScope(ExecutionScopeError),
    InvalidFuelCheckInterval(u32),
    InvalidEpochCheckInterval(u32),
    InterruptionModeConflict {
        active: &'static str,
        requested: &'static str,
    },
    FuelOverflow,
    OutOfFuel {
        needed: u64,
        remaining: u64,
    },
    EpochDeadlineReached {
        current: u64,
        deadline: u64,
    },
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::StackUnderflow => write!(f, "stack underflow"),
            VmError::TypeMismatch(expected) => write!(f, "type mismatch: expected {expected}"),
            VmError::DivisionByZero => write!(f, "division by zero"),
            VmError::IntegerOverflow(operation) => {
                write!(f, "integer overflow in {operation}")
            }
            VmError::InvalidShift(value) => {
                write!(f, "invalid shift amount {value}, expected 0..63")
            }
            VmError::InvalidConstant(index) => write!(f, "invalid constant {index}"),
            VmError::InvalidLocal(index) => write!(f, "invalid local {index}"),
            VmError::InvalidCall(index) => write!(f, "invalid call target {index}"),
            VmError::InvalidCallArity {
                import,
                expected,
                got,
            } => write!(
                f,
                "invalid call arity for import '{import}': expected {expected}, got {got}",
            ),
            VmError::InvalidFrameState(message) => {
                write!(f, "invalid execution frame state: {message}")
            }
            VmError::FrameAllocationLimit { requested, limit } => write!(
                f,
                "frame local allocation of {requested} slots exceeds limit {limit}"
            ),
            VmError::InvalidCallable => write!(f, "callvalue operand is not callable"),

            VmError::InvalidCallablePrototype(id) => {
                write!(f, "invalid callable prototype {id}")
            }
            VmError::InvalidCallablePrototypeId(id) => {
                write!(f, "invalid callable prototype id {id}")
            }
            VmError::InvalidBranchTarget { target } => {
                write!(
                    f,
                    "branch target {target} leaves the active function region"
                )
            }
            VmError::CallableArityMismatch {
                prototype_id,
                expected,
                got,
            } => write!(
                f,
                "invalid call arity for callable {prototype_id}: expected {expected}, got {got}"
            ),
            VmError::CallScriptRequiresEnvironment(prototype_id) => write!(
                f,
                "callscript prototype {prototype_id} requires a callable environment"
            ),
            VmError::CallStackOverflow { limit } => {
                write!(f, "script call stack limit {limit} exceeded")
            }
            VmError::InvalidCallStackLimit(limit) => {
                write!(
                    f,
                    "invalid script call stack limit {limit}: expected a positive value"
                )
            }
            VmError::UnboundImport(name) => write!(f, "unbound host import '{name}'"),
            VmError::InvalidOpcode(opcode) => write!(f, "invalid opcode {opcode}"),
            VmError::BytecodeBounds => write!(f, "bytecode bounds"),
            VmError::HostError(message) => write!(f, "host error: {message}"),
            VmError::JitNative(message) => write!(f, "jit native error: {message}"),
            VmError::ExecutionScope(error) => write!(f, "execution scope error: {error}"),
            VmError::InvalidFuelCheckInterval(value) => {
                write!(f, "invalid fuel check interval {value}, expected >= 1")
            }
            VmError::InvalidEpochCheckInterval(value) => {
                write!(f, "invalid epoch check interval {value}, expected >= 1")
            }
            VmError::InterruptionModeConflict { active, requested } => write!(
                f,
                "{requested} interruption cannot be enabled while {active} interruption is active"
            ),
            VmError::FuelOverflow => write!(f, "fuel arithmetic overflow"),
            VmError::OutOfFuel { needed, remaining } => write!(
                f,
                "out of fuel: needed {needed} units, remaining {remaining}"
            ),
            VmError::EpochDeadlineReached { current, deadline } => write!(
                f,
                "epoch deadline reached: current epoch {current}, deadline {deadline}"
            ),
        }
    }
}

impl std::error::Error for VmError {}

pub type VmResult<T> = Result<T, VmError>;

pub const DEFAULT_MAX_SCRIPT_CALL_DEPTH: usize = 1024;

/// Default bound on nested fragment-entry invocations. Each level is one
/// suspended outer run plus one private interpreter loop on the Rust stack,
/// so the limit is deliberately small and is enforced independently of fuel
/// metering (a fragment->host->fragment cycle must fail closed even when
/// interruption is disabled).
pub const DEFAULT_MAX_FRAGMENT_CALL_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmStatus {
    Halted,
    Yielded,
    Waiting(HostOpId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmYieldReason {
    Fuel,
    Epoch,
    Host,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterpreterMetrics {
    pub operand_hint_hit_count: u64,
    pub operand_hint_miss_count: u64,
    pub typed_builtin_fast_path_count: u64,
    pub projection_fast_path_count: u64,
    pub generic_builtin_call_count: u64,
    pub scalar_superinstruction_count: u64,
    pub local_type_hint_hit_count: u64,
}

type PackedOperandTypes = u8;

const NO_OPERAND_TYPE_HINT: PackedOperandTypes = 0;
const INT_INT_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Int, ValueType::Int);
const FLOAT_FLOAT_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Float, ValueType::Float);
const BOOL_BOOL_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Bool, ValueType::Bool);
const STRING_STRING_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::String, ValueType::String);
const BYTES_BYTES_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Bytes, ValueType::Bytes);
const NULL_NULL_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Null, ValueType::Null);
const INT_UNARY_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Int, ValueType::Unknown);
const FLOAT_UNARY_OPERAND_TYPE_HINT: PackedOperandTypes =
    pack_operand_types(ValueType::Float, ValueType::Unknown);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmFrameContinuation {
    Halt,
    ResumeBytecode { return_ip: usize },
    ReturnToHost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmExecutionFrameSnapshot {
    pub continuation: VmFrameContinuation,
    pub operand_stack_base: usize,
    pub local_base: usize,
    pub local_count: usize,
    pub prototype_id: Option<u32>,
}

/// Why a fragment could not be appended or invoked.
#[derive(Debug)]
pub enum FragmentError {
    /// Compilation failed exactly as the production pipeline reports it.
    Compile(crate::compiler::SourcePathError),
    /// The append/relocation contract failed.
    Append(AppendError),
    /// The VM state does not admit this operation.
    Frame(VmError),
}

impl From<crate::compiler::SourcePathError> for FragmentError {
    fn from(error: crate::compiler::SourcePathError) -> Self {
        Self::Compile(error)
    }
}

impl From<AppendError> for FragmentError {
    fn from(error: AppendError) -> Self {
        Self::Append(error)
    }
}

impl From<VmError> for FragmentError {
    fn from(error: VmError) -> Self {
        Self::Frame(error)
    }
}

impl std::fmt::Display for FragmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FragmentError::Compile(error) => error.fmt(f),
            FragmentError::Append(error) => error.fmt(f),
            FragmentError::Frame(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for FragmentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FragmentError::Compile(error) => Some(error),
            FragmentError::Append(error) => Some(error),
            FragmentError::Frame(error) => Some(error),
        }
    }
}

/// Interpreter state saved across a same-VM fragment invocation. The outer
/// run is suspended, not unwound: `ip`, the operand stack, the frame list,
/// host-return/yield slots, call depth and map-iterator frames must all be
/// restored because the nested loop overwrites them.
struct FragmentCallBaseline {
    ip: usize,
    stack_len: usize,
    frame_len: usize,
    host_return: Option<Value>,
    yield_reason: Option<VmYieldReason>,
    call_depth: usize,
    active_local_base: usize,
    active_operand_stack_base: usize,
    /// Depth of the first map-iterator frame the nested run may touch. Frames
    /// at and above this index are moved into `map_iterator_frames` while the
    /// fragment runs, so the nested loop cannot mutate (or drop) the host
    /// iterator frame that is in flight, and the restore puts the exact slots
    /// back instead of only trimming the vector length.
    map_iterator_base: usize,
    map_iterator_frames: Vec<Vec<Option<MapIteratorState>>>,
}

pub struct Vm {
    program: Arc<Program>,
    pub(crate) engine: Engine,
    pub(crate) instance: Instance,
    pub(crate) run_ctx: RunContext,
    pub(crate) host: HostRuntime,
    /// Growth guard for appended fragments. Per-VM and caller-settable.
    fragment_budget: FragmentBudget,
    /// Bound on nested fragment-entry invocations (see
    /// [`DEFAULT_MAX_FRAGMENT_CALL_DEPTH`]). Per-VM and caller-settable.
    max_fragment_call_depth: usize,
}

pub(crate) enum ExecOutcome {
    Continue,
    Halted,
    Yielded,
    Waiting(HostOpId),
}

#[inline(always)]
fn logical_shr_i64(value: i64, amount: u32) -> i64 {
    ((value as u64) >> amount) as i64
}

#[inline(always)]
const fn pack_operand_types(lhs: ValueType, rhs: ValueType) -> PackedOperandTypes {
    lhs as u8 | ((rhs as u8) << 4)
}

#[inline(always)]
const fn unpack_operand_type(raw: u8) -> ValueType {
    match raw & 0x0F {
        1 => ValueType::Null,
        2 => ValueType::Int,
        3 => ValueType::Float,
        4 => ValueType::Bool,
        5 => ValueType::String,
        6 => ValueType::Bytes,
        7 => ValueType::Array,
        8 => ValueType::Map,
        9 => ValueType::Callable,
        _ => ValueType::Unknown,
    }
}

#[inline(always)]
const fn unpack_operand_types(hint: PackedOperandTypes) -> (ValueType, ValueType) {
    (unpack_operand_type(hint), unpack_operand_type(hint >> 4))
}

#[inline(always)]
pub(crate) fn checked_int_div(lhs: i64, rhs: i64) -> VmResult<i64> {
    if rhs == 0 {
        return Err(VmError::DivisionByZero);
    }
    if lhs == i64::MIN && rhs == -1 {
        return Err(VmError::IntegerOverflow("division"));
    }
    Ok(lhs / rhs)
}

#[inline(always)]
pub(crate) fn checked_int_rem(lhs: i64, rhs: i64) -> VmResult<i64> {
    if rhs == 0 {
        return Err(VmError::DivisionByZero);
    }
    if lhs == i64::MIN && rhs == -1 {
        return Err(VmError::IntegerOverflow("remainder"));
    }
    Ok(lhs % rhs)
}

fn compute_program_cache_key(program: &Program) -> u64 {
    let mut hasher = StableHasher::default();
    crate::bytecode::BYTECODE_ABI_VERSION.hash(&mut hasher);
    native::NATIVE_CALLABLE_ABI_VERSION.hash(&mut hasher);
    program.code.hash(&mut hasher);
    program.local_count.hash(&mut hasher);
    for constant in &program.constants {
        hash_value(constant, &mut hasher);
    }
    program.imports.hash(&mut hasher);
    let has_host_import_schemas = program.host_import_schemas.iter().any(Option::is_some);
    has_host_import_schemas.hash(&mut hasher);
    if has_host_import_schemas {
        program.host_import_schemas.hash(&mut hasher);
    }
    program.script_functions.hash(&mut hasher);
    program.function_regions.hash(&mut hasher);
    program.root_callable_bindings.hash(&mut hasher);
    program.exported_callables.hash(&mut hasher);
    program.callable_prototypes.len().hash(&mut hasher);
    for prototype in &program.callable_prototypes {
        prototype.kind.hash(&mut hasher);
        prototype.target.hash(&mut hasher);
        prototype.arity.hash(&mut hasher);
        prototype.frame_local_count.hash(&mut hasher);
        prototype.parameter_slots.hash(&mut hasher);
        prototype.capture_source_slots.hash(&mut hasher);
        prototype.capture_slots.hash(&mut hasher);
        prototype.capture_modes.hash(&mut hasher);
        prototype.self_slot.hash(&mut hasher);
        match &prototype.schema {
            Some(schema) => {
                1u8.hash(&mut hasher);
                hash_type_schema(schema, &mut hasher);
            }
            None => 0u8.hash(&mut hasher),
        }
    }
    hash_type_map(program.type_map.as_ref(), &mut hasher);
    let mut named_struct_decls = program.named_struct_decls.iter().collect::<Vec<_>>();
    named_struct_decls.sort_unstable_by_key(|(name, _)| *name);
    named_struct_decls.len().hash(&mut hasher);
    for (name, decl) in named_struct_decls {
        name.hash(&mut hasher);
        decl.type_params.hash(&mut hasher);
        hash_type_schema(&decl.body_schema, &mut hasher);
    }
    // Declared names select a different merge outcome at the fragment seam, so
    // they are program identity. Hashed only when present: programs without
    // guest types keep their pre-change cache key exactly.
    if !program.guest_type_declared_names.is_empty() {
        let mut declared_names = program.guest_type_declared_names.iter().collect::<Vec<_>>();
        declared_names.sort_unstable_by_key(|(internal, _)| *internal);
        declared_names.len().hash(&mut hasher);
        for (internal, declared) in declared_names {
            internal.hash(&mut hasher);
            declared.hash(&mut hasher);
        }
    }
    program.ret_cleanups.len().hash(&mut hasher);
    for plan in &program.ret_cleanups {
        plan.site.hash(&mut hasher);
        plan.locals.len().hash(&mut hasher);
        for local in &plan.locals {
            local.slot.hash(&mut hasher);
            hash_type_schema(&local.schema, &mut hasher);
        }
    }
    // Fragment appendix records are program identity too: the same code bytes
    // can carry different entry tables, so backend keys must not alias.
    program.fragment_entries().len().hash(&mut hasher);
    for entry in program.fragment_entries() {
        entry.prototype_id.hash(&mut hasher);
        entry.prototypes.start.hash(&mut hasher);
        entry.prototypes.end.hash(&mut hasher);
        entry.constants.start.hash(&mut hasher);
        entry.constants.end.hash(&mut hasher);
        entry.code.start.hash(&mut hasher);
        entry.code.end.hash(&mut hasher);
        entry.local_count.hash(&mut hasher);
        entry.root_callable_bindings.hash(&mut hasher);
        match &entry.label {
            Some(label) => {
                1u8.hash(&mut hasher);
                label.hash(&mut hasher);
            }
            None => 0u8.hash(&mut hasher),
        }
    }
    hasher.finish()
}

fn hash_type_map(type_map: Option<&crate::bytecode::TypeMap>, state: &mut impl Hasher) {
    let Some(type_map) = type_map else {
        0u8.hash(state);
        return;
    };

    1u8.hash(state);
    type_map.strict_types.hash(state);
    type_map.local_types.hash(state);
    hash_local_schemas(&type_map.local_schemas, state);
    type_map.callable_slots.hash(state);
    type_map.optional_slots.hash(state);
    let mut operand_entries = type_map
        .operand_types
        .iter()
        .map(|(offset, pair)| (*offset, *pair))
        .collect::<Vec<_>>();
    operand_entries.sort_unstable_by_key(|(offset, _)| *offset);
    operand_entries.hash(state);
}

fn hash_local_schemas(schemas: &[Option<crate::compiler::TypeSchema>], state: &mut impl Hasher) {
    schemas.len().hash(state);
    for schema in schemas {
        match schema {
            Some(schema) => {
                1u8.hash(state);
                hash_type_schema(schema, state);
            }
            None => 0u8.hash(state),
        }
    }
}

#[derive(Clone, Copy)]
enum NamedStructOrigin {
    Host,
    Guest,
}

#[derive(Clone, Copy)]
struct NamedStructLookup<'a> {
    host: &'a HashMap<String, crate::compiler::TypeSchema>,
    guest: &'a HashMap<String, crate::compiler::StructDecl>,
}

impl<'a> NamedStructLookup<'a> {
    fn body(
        self,
        name: &str,
        args: &[crate::compiler::TypeSchema],
    ) -> Option<(crate::compiler::TypeSchema, NamedStructOrigin)> {
        if let Some(body) = self.host.get(name) {
            if !args.is_empty() {
                return None;
            }
            return Some((body.clone(), NamedStructOrigin::Host));
        }
        let decl = self.guest.get(name)?;
        if decl.type_params.len() != args.len() {
            return None;
        }
        let body = if args.is_empty() {
            decl.body_schema.clone()
        } else {
            let bindings = decl
                .type_params
                .iter()
                .cloned()
                .zip(args.iter().cloned())
                .collect::<HashMap<_, _>>();
            substitute_named_struct_schema(&decl.body_schema, &bindings)
        };
        Some((body, NamedStructOrigin::Guest))
    }
}

pub(crate) fn resolve_named_struct_body(
    host: &HashMap<String, crate::compiler::TypeSchema>,
    guest: &HashMap<String, crate::compiler::StructDecl>,
    name: &str,
    args: &[crate::compiler::TypeSchema],
) -> Option<crate::compiler::TypeSchema> {
    NamedStructLookup { host, guest }
        .body(name, args)
        .map(|(body, _origin)| body)
}

fn substitute_named_struct_schema(
    schema: &crate::compiler::TypeSchema,
    bindings: &HashMap<String, crate::compiler::TypeSchema>,
) -> crate::compiler::TypeSchema {
    use crate::compiler::TypeSchema;

    match schema {
        TypeSchema::GenericParam(name) => bindings
            .get(name)
            .cloned()
            .unwrap_or_else(|| schema.clone()),
        TypeSchema::Optional(inner) => {
            TypeSchema::Optional(Box::new(substitute_named_struct_schema(inner, bindings)))
        }
        TypeSchema::Option(inner) => {
            TypeSchema::Option(Box::new(substitute_named_struct_schema(inner, bindings)))
        }
        TypeSchema::Named(name, args) => TypeSchema::Named(
            name.clone(),
            args.iter()
                .map(|arg| substitute_named_struct_schema(arg, bindings))
                .collect(),
        ),
        TypeSchema::Array(inner) => {
            TypeSchema::Array(Box::new(substitute_named_struct_schema(inner, bindings)))
        }
        TypeSchema::ArrayTuple(items) => TypeSchema::ArrayTuple(
            items
                .iter()
                .map(|item| substitute_named_struct_schema(item, bindings))
                .collect(),
        ),
        TypeSchema::ArrayTupleRest { prefix, rest } => TypeSchema::ArrayTupleRest {
            prefix: prefix
                .iter()
                .map(|item| substitute_named_struct_schema(item, bindings))
                .collect(),
            rest: Box::new(substitute_named_struct_schema(rest, bindings)),
        },
        TypeSchema::Map(inner) => {
            TypeSchema::Map(Box::new(substitute_named_struct_schema(inner, bindings)))
        }
        TypeSchema::Object(fields) => TypeSchema::Object(
            fields
                .iter()
                .map(|(name, field)| {
                    (
                        name.clone(),
                        substitute_named_struct_schema(field, bindings),
                    )
                })
                .collect(),
        ),
        TypeSchema::Callable { params, result } => TypeSchema::Callable {
            params: params
                .iter()
                .map(|param| substitute_named_struct_schema(param, bindings))
                .collect(),
            result: Box::new(substitute_named_struct_schema(result, bindings)),
        },
        TypeSchema::Result { ok, err } => TypeSchema::Result {
            ok: Box::new(substitute_named_struct_schema(ok, bindings)),
            err: Box::new(substitute_named_struct_schema(err, bindings)),
        },
        _ => schema.clone(),
    }
}

pub(crate) fn split_result_carrier(value: &Value) -> VmResult<(bool, Option<&Value>)> {
    let Value::Map(entries) = value else {
        return Err(VmError::TypeMismatch("result"));
    };
    if entries.len() > 2 {
        return Err(VmError::TypeMismatch("result"));
    }
    for (key, _) in entries.iter() {
        let Value::String(name) = key else {
            return Err(VmError::TypeMismatch("result"));
        };
        if name.as_str() != "tag" && name.as_str() != "payload" {
            return Err(VmError::TypeMismatch("result"));
        }
    }
    let Some(Value::Bool(ok)) = entries.get(&Value::string("tag")) else {
        return Err(VmError::TypeMismatch("result"));
    };
    Ok((*ok, entries.get(&Value::string("payload"))))
}

fn result_schema_accepts_missing_payload(schema: &crate::compiler::TypeSchema) -> bool {
    matches!(
        schema,
        crate::compiler::TypeSchema::Null
            | crate::compiler::TypeSchema::Unit
            | crate::compiler::TypeSchema::Optional(_)
            | crate::compiler::TypeSchema::Unknown
    )
}

fn validate_value_against_type_schema(
    value: &Value,
    schema: &crate::compiler::TypeSchema,
    resources: &ResourceTable,
    validate_scalars: bool,
    named_struct_schemas: NamedStructLookup<'_>,
) -> VmResult<()> {
    validate_value_against_type_schema_walk(
        value,
        schema,
        resources,
        validate_scalars,
        named_struct_schemas,
        0,
        &mut 0,
    )
}

fn charge_named_schema_node(nodes: &mut usize) -> VmResult<()> {
    *nodes = nodes.saturating_add(1);
    if *nodes > crate::host_api::MAX_HOST_SCHEMA_NODES {
        return Err(VmError::HostError(format!(
            "named struct schema exceeded complexity limit {}",
            crate::host_api::MAX_HOST_SCHEMA_NODES
        )));
    }
    Ok(())
}

fn validate_value_against_type_schema_walk(
    value: &Value,
    schema: &crate::compiler::TypeSchema,
    resources: &ResourceTable,
    validate_scalars: bool,
    named_struct_schemas: NamedStructLookup<'_>,
    depth: usize,
    nodes: &mut usize,
) -> VmResult<()> {
    use crate::compiler::TypeSchema;

    charge_named_schema_node(nodes)?;
    if depth > crate::host_api::MAX_HOST_SCHEMA_DEPTH {
        return Err(VmError::HostError(format!(
            "named struct schema exceeded depth limit {}",
            crate::host_api::MAX_HOST_SCHEMA_DEPTH
        )));
    }

    match schema {
        TypeSchema::Unknown | TypeSchema::GenericParam(_) => Ok(()),
        TypeSchema::Null => {
            if !validate_scalars || matches!(value, Value::Null) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("null"))
            }
        }
        TypeSchema::Unit => {
            if !validate_scalars || matches!(value, Value::Null) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("()"))
            }
        }
        TypeSchema::Int => {
            if !validate_scalars || matches!(value, Value::Int(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("int"))
            }
        }
        TypeSchema::Float => {
            if !validate_scalars || matches!(value, Value::Float(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("float"))
            }
        }
        TypeSchema::Number => {
            if !validate_scalars || matches!(value, Value::Int(_) | Value::Float(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("number"))
            }
        }
        TypeSchema::Bool => {
            if !validate_scalars || matches!(value, Value::Bool(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("bool"))
            }
        }
        TypeSchema::String => {
            if !validate_scalars || matches!(value, Value::String(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("string"))
            }
        }
        TypeSchema::Bytes => {
            if !validate_scalars || matches!(value, Value::Bytes(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("bytes"))
            }
        }
        TypeSchema::Optional(inner) => {
            if matches!(value, Value::Null) {
                Ok(())
            } else {
                validate_value_against_type_schema_walk(
                    value,
                    inner,
                    resources,
                    validate_scalars,
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                )
            }
        }
        TypeSchema::Option(inner) => {
            let (some, payload) = crate::option::payload(value)?;
            if !some {
                return Ok(());
            }
            match payload {
                Some(payload) => validate_value_against_type_schema_walk(
                    payload,
                    inner,
                    resources,
                    validate_scalars,
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                ),
                // Only a proven logical Unit payload may be restored from a
                // missing physical entry.
                None if matches!(inner.as_ref(), TypeSchema::Unit) => {
                    validate_value_against_type_schema_walk(
                        &Value::Null,
                        inner,
                        resources,
                        validate_scalars,
                        named_struct_schemas,
                        depth + 1,
                        nodes,
                    )
                }
                None => Err(VmError::TypeMismatch("Option Some payload")),
            }
        }
        TypeSchema::Named(name, args) => {
            if !matches!(value, Value::Map(_)) {
                return Err(VmError::TypeMismatch("map"));
            }
            let Some((body, origin)) = named_struct_schemas.body(name, args) else {
                return Err(VmError::HostError(format!("unknown named struct '{name}'")));
            };
            match &body {
                TypeSchema::Object(fields) => validate_named_object_fields(
                    value,
                    fields,
                    resources,
                    matches!(origin, NamedStructOrigin::Host),
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                ),
                _ => validate_value_against_type_schema_walk(
                    value,
                    &body,
                    resources,
                    true,
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                ),
            }
        }
        TypeSchema::Map(inner) => {
            let Value::Map(values) = value else {
                return Err(VmError::TypeMismatch("map"));
            };
            if !schema_contains_resource(inner, named_struct_schemas) {
                return Ok(());
            }
            for (_, value) in values.iter() {
                validate_value_against_type_schema_walk(
                    value,
                    inner,
                    resources,
                    false,
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                )?;
            }
            Ok(())
        }
        TypeSchema::Object(fields) => {
            let Value::Map(values) = value else {
                return Err(VmError::TypeMismatch("object"));
            };
            for (name, field_schema) in fields {
                if !schema_contains_resource(field_schema, named_struct_schemas) {
                    continue;
                }
                if let Some(field) = values.get(&Value::string(name)) {
                    validate_value_against_type_schema_walk(
                        field,
                        field_schema,
                        resources,
                        false,
                        named_struct_schemas,
                        depth + 1,
                        nodes,
                    )?;
                }
            }
            Ok(())
        }
        TypeSchema::Array(inner) => {
            let Value::Array(values) = value else {
                return Err(VmError::TypeMismatch("array"));
            };
            if !schema_contains_resource(inner, named_struct_schemas) {
                return Ok(());
            }
            for value in values.iter() {
                validate_value_against_type_schema_walk(
                    value,
                    inner,
                    resources,
                    false,
                    named_struct_schemas,
                    depth + 1,
                    nodes,
                )?;
            }
            Ok(())
        }
        TypeSchema::ArrayTuple(items) => {
            let Value::Array(values) = value else {
                return Err(VmError::TypeMismatch("tuple"));
            };
            if !schema_contains_resource(schema, named_struct_schemas) {
                return Ok(());
            }
            if values.len() != items.len() {
                return Err(VmError::TypeMismatch("tuple"));
            }
            for (value, item) in values.iter().zip(items) {
                if schema_contains_resource(item, named_struct_schemas) {
                    validate_value_against_type_schema_walk(
                        value,
                        item,
                        resources,
                        false,
                        named_struct_schemas,
                        depth + 1,
                        nodes,
                    )?;
                }
            }
            Ok(())
        }
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            let Value::Array(values) = value else {
                return Err(VmError::TypeMismatch("tuple"));
            };
            if !schema_contains_resource(schema, named_struct_schemas) {
                return Ok(());
            }
            if values.len() < prefix.len() {
                return Err(VmError::TypeMismatch("tuple"));
            }
            for (value, item) in values.iter().zip(prefix) {
                if schema_contains_resource(item, named_struct_schemas) {
                    validate_value_against_type_schema_walk(
                        value,
                        item,
                        resources,
                        false,
                        named_struct_schemas,
                        depth + 1,
                        nodes,
                    )?;
                }
            }
            if schema_contains_resource(rest, named_struct_schemas) {
                for value in values.iter().skip(prefix.len()) {
                    validate_value_against_type_schema_walk(
                        value,
                        rest,
                        resources,
                        false,
                        named_struct_schemas,
                        depth + 1,
                        nodes,
                    )?;
                }
            }
            Ok(())
        }
        TypeSchema::Callable { .. } => {
            if matches!(value, Value::Callable(_)) {
                Ok(())
            } else {
                Err(VmError::TypeMismatch("callable"))
            }
        }
        TypeSchema::Resource(key) => {
            let Value::Int(raw) = value else {
                return Err(VmError::TypeMismatch("resource"));
            };
            let handle = ResourceHandle::from_raw(*raw as u64)
                .map_err(|error| VmError::HostError(error.to_string()))?;
            resources
                .validate_resource_type_key(handle, key)
                .map_err(|error| VmError::HostError(error.to_string()))
        }
        TypeSchema::Result { ok, err } => {
            let (is_ok, payload) = split_result_carrier(value)?;
            let active = if is_ok { ok.as_ref() } else { err.as_ref() };
            match payload {
                Some(payload) => validate_value_against_type_schema_walk(
                    payload,
                    active,
                    resources,
                    validate_scalars,
                    named_struct_schemas,
                    depth,
                    nodes,
                ),
                None if result_schema_accepts_missing_payload(active) => {
                    validate_value_against_type_schema_walk(
                        &Value::Null,
                        active,
                        resources,
                        validate_scalars,
                        named_struct_schemas,
                        depth,
                        nodes,
                    )
                }
                None => Err(VmError::TypeMismatch("result")),
            }
        }
    }
}

fn validate_named_object_fields(
    value: &Value,
    fields: &HashMap<String, crate::compiler::TypeSchema>,
    resources: &ResourceTable,
    validate_scalars: bool,
    named_struct_schemas: NamedStructLookup<'_>,
    depth: usize,
    nodes: &mut usize,
) -> VmResult<()> {
    use crate::compiler::TypeSchema;

    let Value::Map(values) = value else {
        return Err(VmError::TypeMismatch("map"));
    };
    for (name, field_schema) in fields {
        match values.get(&Value::string(name)) {
            Some(field) => validate_value_against_type_schema_walk(
                field,
                field_schema,
                resources,
                validate_scalars,
                named_struct_schemas,
                depth,
                nodes,
            )?,
            None if matches!(field_schema, TypeSchema::Optional(_))
                || (!validate_scalars
                    && !schema_contains_resource(field_schema, named_struct_schemas)) => {}
            None => return Err(VmError::TypeMismatch("object")),
        }
    }
    Ok(())
}

fn schema_contains_resource(
    schema: &crate::compiler::TypeSchema,
    named_struct_schemas: NamedStructLookup<'_>,
) -> bool {
    schema_contains_resource_walk(schema, named_struct_schemas, 0, &mut HashSet::new(), &mut 0)
}

fn schema_contains_resource_walk(
    schema: &crate::compiler::TypeSchema,
    named_struct_schemas: NamedStructLookup<'_>,
    depth: usize,
    active: &mut HashSet<String>,
    nodes: &mut usize,
) -> bool {
    use crate::compiler::TypeSchema;

    *nodes = nodes.saturating_add(1);
    if depth > crate::host_api::MAX_HOST_SCHEMA_DEPTH
        || *nodes > crate::host_api::MAX_HOST_SCHEMA_NODES
    {
        return true;
    }

    match schema {
        TypeSchema::Resource(_) => true,
        TypeSchema::Result { ok, err } => {
            schema_contains_resource_walk(ok, named_struct_schemas, depth + 1, active, nodes)
                || schema_contains_resource_walk(
                    err,
                    named_struct_schemas,
                    depth + 1,
                    active,
                    nodes,
                )
        }
        TypeSchema::Optional(inner)
        | TypeSchema::Option(inner)
        | TypeSchema::Array(inner)
        | TypeSchema::Map(inner) => {
            schema_contains_resource_walk(inner, named_struct_schemas, depth + 1, active, nodes)
        }
        TypeSchema::Object(fields) => fields.values().any(|field| {
            schema_contains_resource_walk(field, named_struct_schemas, depth + 1, active, nodes)
        }),
        TypeSchema::ArrayTuple(items) => items.iter().any(|item| {
            schema_contains_resource_walk(item, named_struct_schemas, depth + 1, active, nodes)
        }),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().any(|item| {
                schema_contains_resource_walk(item, named_struct_schemas, depth + 1, active, nodes)
            }) || schema_contains_resource_walk(
                rest,
                named_struct_schemas,
                depth + 1,
                active,
                nodes,
            )
        }
        TypeSchema::Named(name, args) => {
            if args.iter().any(|arg| {
                schema_contains_resource_walk(arg, named_struct_schemas, depth + 1, active, nodes)
            }) {
                return true;
            }
            let Some((body, _)) = named_struct_schemas.body(name, args) else {
                return true;
            };
            if !active.insert(name.clone()) {
                return false;
            }
            let contains = schema_contains_resource_walk(
                &body,
                named_struct_schemas,
                depth + 1,
                active,
                nodes,
            );
            active.remove(name);
            contains
        }
        TypeSchema::GenericParam(_)
        | TypeSchema::Callable { .. }
        | TypeSchema::Unknown
        | TypeSchema::Null
        | TypeSchema::Unit
        | TypeSchema::Int
        | TypeSchema::Float
        | TypeSchema::Number
        | TypeSchema::Bool
        | TypeSchema::String
        | TypeSchema::Bytes => false,
    }
}

fn map_callable_schema_error(error: VmError, context: &'static str) -> VmError {
    match error {
        VmError::HostError(_) => error,
        _ => VmError::TypeMismatch(context),
    }
}

fn hash_type_schema(schema: &crate::compiler::TypeSchema, state: &mut impl Hasher) {
    use crate::compiler::TypeSchema;

    match schema {
        TypeSchema::Unknown => 0u8.hash(state),
        TypeSchema::Null => 1u8.hash(state),
        TypeSchema::Unit => 20u8.hash(state),
        TypeSchema::Int => 2u8.hash(state),
        TypeSchema::Float => 3u8.hash(state),
        TypeSchema::Number => 4u8.hash(state),
        TypeSchema::Bool => 5u8.hash(state),
        TypeSchema::String => 6u8.hash(state),
        TypeSchema::Bytes => 7u8.hash(state),
        TypeSchema::Optional(inner) => {
            16u8.hash(state);
            hash_type_schema(inner, state);
        }
        TypeSchema::Option(inner) => {
            19u8.hash(state);
            hash_type_schema(inner, state);
        }
        TypeSchema::GenericParam(name) => {
            8u8.hash(state);
            name.hash(state);
        }
        TypeSchema::Named(name, type_args) => {
            9u8.hash(state);
            name.hash(state);
            type_args.len().hash(state);
            for arg in type_args {
                hash_type_schema(arg, state);
            }
        }
        TypeSchema::Array(item) => {
            10u8.hash(state);
            hash_type_schema(item, state);
        }
        TypeSchema::ArrayTuple(items) => {
            11u8.hash(state);
            items.len().hash(state);
            for item in items {
                hash_type_schema(item, state);
            }
        }
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            12u8.hash(state);
            prefix.len().hash(state);
            for item in prefix {
                hash_type_schema(item, state);
            }
            hash_type_schema(rest, state);
        }
        TypeSchema::Map(item) => {
            13u8.hash(state);
            hash_type_schema(item, state);
        }
        TypeSchema::Object(fields) => {
            14u8.hash(state);
            let mut entries = fields.iter().collect::<Vec<_>>();
            entries.sort_unstable_by(|lhs, rhs| lhs.0.cmp(rhs.0));
            for (key, value) in entries {
                key.hash(state);
                hash_type_schema(value, state);
            }
        }
        TypeSchema::Callable { params, result } => {
            15u8.hash(state);
            params.len().hash(state);
            for param in params {
                hash_type_schema(param, state);
            }
            hash_type_schema(result, state);
        }
        TypeSchema::Result { ok, err } => {
            18u8.hash(state);
            hash_type_schema(ok, state);
            hash_type_schema(err, state);
        }
        TypeSchema::Resource(key) => {
            17u8.hash(state);
            key.hash(state);
        }
    }
}

fn inline_compatible_callable_prototype(value: &Value) -> Option<u32> {
    match value {
        Value::Callable(callable)
            if callable.kind == crate::CallableKind::FunctionItem && callable.env.is_none() =>
        {
            Some(callable.prototype_id)
        }
        _ => None,
    }
}

fn checked_frame_end(local_base: usize, local_count: usize) -> VmResult<usize> {
    if local_count > MAX_FRAME_LOCAL_COUNT {
        return Err(VmError::FrameAllocationLimit {
            requested: local_count,
            limit: MAX_FRAME_LOCAL_COUNT,
        });
    }
    local_base
        .checked_add(local_count)
        .ok_or(VmError::FrameAllocationLimit {
            requested: local_count,
            limit: MAX_FRAME_LOCAL_COUNT,
        })
}

fn validate_frame_allocation_limits(program: &Program) -> VmResult<()> {
    if program.local_count > MAX_FRAME_LOCAL_COUNT {
        return Err(VmError::FrameAllocationLimit {
            requested: program.local_count,
            limit: MAX_FRAME_LOCAL_COUNT,
        });
    }
    if let Some(prototype) = program
        .callable_prototypes
        .iter()
        .find(|prototype| prototype.frame_local_count > MAX_FRAME_LOCAL_COUNT)
    {
        return Err(VmError::FrameAllocationLimit {
            requested: prototype.frame_local_count,
            limit: MAX_FRAME_LOCAL_COUNT,
        });
    }
    Ok(())
}

/// Root callable bindings owned by `prototype_id`'s own frame.
///
/// Every appended fragment owns a prototype-id range plus the synthetic entry
/// id immediately after it. That frame set (the entry's own prototypes **and**
/// the synthetic entry) executes the fragment's shared frame layout, so it sees
/// only the fragment's relocated bindings; parent prototypes keep the parent's
/// table. Installing the parent's table into every frame would inject parent
/// functions into a fragment's slots (and abort wherever frame sizes differ).
fn root_callable_bindings_for(program: &Program, prototype_id: u32) -> &[RootCallableBinding] {
    for entry in program.fragment_entries() {
        if prototype_id == entry.prototype_id || entry.prototypes.contains(&prototype_id) {
            return &entry.root_callable_bindings;
        }
    }
    &program.root_callable_bindings
}

impl Vm {
    pub fn new(program: Program) -> Self {
        Self::new_shared_with_jit_config(Arc::new(program), jit::JitConfig::default())
    }

    /// Fallible construction hook used by compiler integrations that may
    /// allocate execution-scope state. This VM revision has no fallible
    /// allocation during construction, so the established constructor is
    /// wrapped without changing its lifecycle semantics.
    pub fn try_new(program: Program) -> VmResult<Self> {
        validate_frame_allocation_limits(&program)?;
        Ok(Self::new(program))
    }

    pub fn new_with_jit_config(program: Program, jit_config: jit::JitConfig) -> Self {
        Self::new_shared_with_jit_config(Arc::new(program), jit_config)
    }

    pub fn new_shared(program: Arc<Program>) -> Self {
        Self::new_shared_with_jit_config(program, jit::JitConfig::default())
    }

    pub fn new_shared_with_jit_config(program: Arc<Program>, jit_config: jit::JitConfig) -> Self {
        let engine = Engine::new(jit_config, &program);
        let mut instance = Instance::new(&program);
        let mut host = HostRuntime::with_standard_composition(crate::standard_composition());
        instance.initialize_root_callable_bindings(&program, |entries| {
            callable_maintenance::after_registration(entries, &mut host.module_state_store);
        });
        Self {
            program,
            engine,
            instance,
            run_ctx: RunContext::default(),
            host,
            fragment_budget: FragmentBudget::default(),
            max_fragment_call_depth: DEFAULT_MAX_FRAGMENT_CALL_DEPTH,
        }
    }

    /// Returns the maximum number of simultaneously active script call frames.
    pub fn max_script_call_depth(&self) -> usize {
        self.instance.max_script_call_depth
    }

    /// Sets the maximum number of simultaneously active script call frames.
    ///
    /// The limit must be greater than zero. Existing active frames are not unwound;
    /// the new limit is checked before the next script frame is entered.
    pub fn set_max_script_call_depth(&mut self, limit: usize) -> VmResult<()> {
        if limit == 0 {
            return Err(VmError::InvalidCallStackLimit(limit));
        }
        self.instance.max_script_call_depth = limit;
        Ok(())
    }

    fn ensure_program_cache_key(&mut self) -> u64 {
        self.engine.ensure_program_cache_key(&self.program)
    }

    #[inline(always)]
    fn fuel_metering_enabled(&self) -> bool {
        self.run_ctx.interrupt_mode == InterruptMode::Fuel
    }

    #[inline(always)]
    fn epoch_interruption_enabled(&self) -> bool {
        self.run_ctx.interrupt_mode == InterruptMode::Epoch
    }

    #[inline(always)]
    fn interruption_enabled(&self) -> bool {
        self.run_ctx.interrupt_mode != InterruptMode::None
    }

    pub fn set_jit_native_bridge_stats_enabled(&mut self, enabled: bool) {
        self.engine.jit_native_bridge_stats_enabled = enabled;
        if !enabled {
            self.engine.jit_native_bridge_counts.clear();
        }
    }

    pub fn jit_native_bridge_stats_enabled(&self) -> bool {
        self.engine.jit_native_bridge_stats_enabled
    }

    pub fn clear_jit_native_bridge_stats(&mut self) {
        self.engine.jit_native_bridge_counts.clear();
    }

    pub fn interpreter_metrics_snapshot(&self) -> InterpreterMetrics {
        InterpreterMetrics {
            operand_hint_hit_count: self.instance.operand_hint_hit_count,
            operand_hint_miss_count: self.instance.operand_hint_miss_count,
            typed_builtin_fast_path_count: self.instance.typed_builtin_fast_path_count,
            projection_fast_path_count: self.instance.projection_fast_path_count,
            generic_builtin_call_count: self.instance.generic_builtin_call_count,
            scalar_superinstruction_count: self.instance.scalar_superinstruction_count,
            local_type_hint_hit_count: self.instance.local_type_hint_hit_count,
        }
    }

    pub fn clear_interpreter_metrics(&mut self) {
        self.instance.operand_hint_hit_count = 0;
        self.instance.operand_hint_miss_count = 0;
        self.instance.typed_builtin_fast_path_count = 0;
        self.instance.projection_fast_path_count = 0;
        self.instance.generic_builtin_call_count = 0;
        self.instance.scalar_superinstruction_count = 0;
        self.instance.local_type_hint_hit_count = 0;
    }

    pub fn jit_native_bridge_stats_snapshot(&self) -> Vec<(&'static str, u64)> {
        let mut entries: Vec<(&'static str, u64)> = self
            .engine
            .jit_native_bridge_counts
            .iter()
            .map(|(name, count)| (*name, *count))
            .collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        entries
    }

    #[allow(dead_code)]
    pub(in crate::vm) fn record_native_bridge_hit(&mut self, bridge_name: &'static str) {
        if !self.engine.jit_native_bridge_stats_enabled {
            return;
        }
        let entry = self
            .engine
            .jit_native_bridge_counts
            .entry(bridge_name)
            .or_insert(0);
        *entry = entry.saturating_add(1);
    }

    /// Reset VM execution state to allow rerunning the same program instance while
    /// preserving JIT artifacts and registered host bindings.
    ///
    /// Locals are reset to `Null`, stack is cleared, and instruction pointer is
    /// rewound to the program entry. In-flight IO work and live IO handles are
    /// retired through the generic execution-scope lifecycle. If generic close
    /// is still pending, the old scope remains retained and VM execution is
    /// blocked until `poll_reset_for_reuse` reaches quiescence.
    /// A successful return only starts the reset; callers must poll
    /// `poll_reset_for_reuse` to obtain the deterministic completion result
    /// before observing an empty scope or reusing the VM.
    ///
    /// Process-backed async IO cleanup must be polled while a live Tokio
    /// runtime is current. An off-runtime poll returns a retryable
    /// `RuntimeRequired` resource error while retaining the old scope,
    /// process/pipes, and pending reset for a later poll under that runtime.
    pub fn reset_for_reuse(&mut self) -> VmResult<()> {
        self.revoke_capture_certification();
        if self.stream_completion_running() {
            return Err(VmError::InvalidFrameState(
                "callable stream completion is running",
            ));
        }
        if let Err(error) = validate_frame_allocation_limits(&self.program) {
            self.host.mark_reset_failed(&error);
            return Err(error);
        }
        let waiting_cleanup = self.cancel_waiting_host_op_with_reason(
            crate::vm::operation::OperationCancelReason::VmReset,
        );
        let stream_cleanup = self.cancel_callable_stream_with_reason(
            crate::vm::operation::OperationCancelReason::VmReset,
        );
        let cleanup_result = match waiting_cleanup {
            Ok(()) => stream_cleanup,
            Err(error) => Err(preserve_stream_cleanup(error, stream_cleanup)),
        };
        if let Err(error) = cleanup_result {
            self.host.mark_reset_failed(&error);
            return Err(error);
        }
        if let Err(error) = self.host.reset_execution_scope() {
            if matches!(
                &error,
                VmError::ExecutionScope(scope_error) if scope_error.is_retryable_cleanup()
            ) {
                // Reset has been accepted and the old scope remains sealed.
                // Clear guest-visible execution state now; a later successful
                // cleanup poll only publishes the retained replacement scope.
                self.run_ctx.reset_for_reuse();
                callable_maintenance::identities_cleared(&mut self.host.module_state_store);
                self.instance.reset(&self.program, |entries| {
                    callable_maintenance::after_registration(
                        entries,
                        &mut self.host.module_state_store,
                    );
                });
                self.engine.reset_runtime_state(&self.program);
            } else {
                self.instance.invalidate_callback_registries();
            }
            return Err(error);
        }
        self.run_ctx.reset_for_reuse();
        callable_maintenance::identities_cleared(&mut self.host.module_state_store);
        self.instance.reset(&self.program, |entries| {
            callable_maintenance::after_registration(entries, &mut self.host.module_state_store);
        });
        self.engine.reset_runtime_state(&self.program);
        if !self.host.scope_reset_pending {
            self.instance.callback_publication_unresolved = false;
        }
        Ok(())
    }

    /// Whether a reset is still waiting for the generic execution scope to
    /// reach quiescence. A pending reset blocks VM execution and pool reuse.
    pub fn scope_reset_pending(&self) -> bool {
        self.host.scope_reset_pending
    }

    /// Whether a reset has reached a terminal error. A terminal reset error
    /// prevents execution and callback publication until the VM is replaced.
    pub(crate) fn scope_reset_error(&self) -> Option<&ExecutionScopeError> {
        self.host.scope_reset_error()
    }

    /// Whether the VM is safe to return to a reuse pool. The execution scope
    /// must still be Active and no reset may be waiting on the old scope.
    pub fn is_reusable(&self) -> bool {
        self.host.is_reusable()
            && self.run_ctx.is_reusable()
            && self.instance.is_reusable(&self.program)
    }

    /// Polls a reset's generic operation/resource close boundary.
    ///
    /// A replacement scope is created only after this returns `Ready(Ok(()))`.
    /// Callers that maintain a VM pool can use this method with their own
    /// waker instead of releasing the VM while its old scope is Closing.
    pub fn poll_reset_for_reuse(&mut self, cx: &mut Context<'_>) -> Poll<VmResult<()>> {
        let was_pending = self.host.scope_reset_pending;
        match self.host.poll_reset_execution_scope(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                if was_pending && !self.host.scope_reset_pending {
                    self.instance.callback_publication_unresolved = false;
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
        }
    }

    fn ensure_callback_publication_resolved(&self) -> VmResult<()> {
        if self.instance.callback_publication_unresolved {
            return Err(VmError::InvalidFrameState(
                "callback publication ownership unresolved; explicit shutdown/reset required",
            ));
        }
        Ok(())
    }

    fn ensure_scope_ready(&mut self) -> VmResult<()> {
        validate_frame_allocation_limits(&self.program)?;
        if self.instance.shutdown {
            return Err(VmError::InvalidFrameState("vm is shut down"));
        }
        self.ensure_callback_publication_resolved()?;
        if let Some(error) = self.host.scope_reset_error().cloned() {
            return Err(VmError::ExecutionScope(error));
        }
        if let Some(error) = self.host.reset_error() {
            return Err(error);
        }
        if self.host.has_pending_stream_terminations() {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            match self.host.poll_stream_terminations(&mut cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Err(error),
                Poll::Pending => {
                    return Err(VmError::HostError(
                        "callable stream termination is not quiescent".to_string(),
                    ));
                }
            }
        }
        if !self.host.scope_reset_pending {
            if self.host.has_pending_bridge_cancellations() {
                return Err(VmError::HostError(
                    "bridge host operation is not quiescent".to_string(),
                ));
            }
            if self.host.execution_scope.is_active() {
                return Ok(());
            }
            return Err(VmError::ExecutionScope(ExecutionScopeError::ScopeClosing));
        }
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match self.poll_reset_for_reuse(&mut cx) {
            Poll::Ready(Ok(())) => Ok(()),
            Poll::Ready(Err(error)) => Err(error),
            Poll::Pending => Err(VmError::ExecutionScope(ExecutionScopeError::ScopeClosing)),
        }
    }

    fn validate_map_iterator_slot(&self, slot: usize) -> VmResult<()> {
        if u8::try_from(slot).is_err() {
            return Err(VmError::HostError(format!(
                "invalid map iterator id {slot}; maximum is {}",
                u8::MAX
            )));
        }
        Ok(())
    }

    pub(crate) fn init_map_iterator(
        &mut self,
        slot: usize,
        map: crate::bytecode::SharedMap,
    ) -> VmResult<()> {
        self.validate_map_iterator_slot(slot)?;
        let depth = self.instance.call_depth;
        if self.instance.map_iterators.len() <= depth {
            self.instance.map_iterators.resize_with(depth + 1, Vec::new);
        }
        let frame = &mut self.instance.map_iterators[depth];
        if frame.len() <= slot {
            frame.resize_with(slot + 1, || None);
        }
        frame[slot] = Some(map_iter::MapIteratorState::new(map));
        Ok(())
    }

    pub(crate) fn advance_map_iterator(&mut self, slot: usize) -> VmResult<bool> {
        self.validate_map_iterator_slot(slot)?;
        let frame = self
            .instance
            .map_iterators
            .get_mut(self.instance.call_depth)
            .ok_or_else(|| {
                VmError::HostError("map iterator frame is not initialized".to_string())
            })?;
        let state = frame
            .get_mut(slot)
            .and_then(Option::as_mut)
            .ok_or_else(|| VmError::HostError("map iterator is not initialized".to_string()))?;
        let has_next = state.advance();
        if !has_next {
            frame[slot] = None;
        }
        Ok(has_next)
    }

    pub(crate) fn take_map_iterator_key(&mut self, slot: usize) -> VmResult<Value> {
        self.validate_map_iterator_slot(slot)?;
        self.instance
            .map_iterators
            .get_mut(self.instance.call_depth)
            .and_then(|frame| frame.get_mut(slot))
            .and_then(Option::as_mut)
            .and_then(map_iter::MapIteratorState::take_key)
            .ok_or_else(|| VmError::HostError("map iterator has no current key".to_string()))
    }

    pub(crate) fn take_map_iterator_value(&mut self, slot: usize) -> VmResult<Value> {
        self.validate_map_iterator_slot(slot)?;
        self.instance
            .map_iterators
            .get_mut(self.instance.call_depth)
            .and_then(|frame| frame.get_mut(slot))
            .and_then(Option::as_mut)
            .and_then(map_iter::MapIteratorState::take_value)
            .ok_or_else(|| VmError::HostError("map iterator has no current value".to_string()))
    }

    pub(crate) fn close_map_iterator(&mut self, slot: usize) -> VmResult<()> {
        self.validate_map_iterator_slot(slot)?;
        if let Some(state) = self
            .instance
            .map_iterators
            .get_mut(self.instance.call_depth)
            .and_then(|frame| frame.get_mut(slot))
        {
            *state = None;
        }
        Ok(())
    }

    fn close_all_map_iterators(&mut self) {
        for frame in &mut self.instance.map_iterators {
            for state in frame {
                state.take();
            }
        }
    }

    #[inline(always)]
    pub(super) fn active_operand_stack_base(&self) -> usize {
        self.instance.active_operand_stack_base_cache
    }

    #[inline(always)]
    pub(super) fn active_operand_stack_len(&self) -> usize {
        self.instance
            .stack
            .len()
            .saturating_sub(self.active_operand_stack_base())
    }

    #[inline(always)]
    pub(super) fn active_frame_key(&self) -> u64 {
        self.instance
            .execution_frames
            .last()
            .and_then(|frame| frame.prototype_id)
            .map(u64::from)
            .unwrap_or(crate::vm::native::ROOT_FRAME_KEY)
    }

    #[inline(always)]
    pub(super) fn active_local_base(&self) -> usize {
        self.instance.active_local_base_cache
    }

    pub(super) fn active_local_types(&self) -> Vec<ValueType> {
        self.instance.locals[self.active_local_base()..]
            .iter()
            .map(|value| match value {
                Value::Null => ValueType::Null,
                Value::Int(_) => ValueType::Int,
                Value::Float(_) => ValueType::Float,
                Value::Bool(_) => ValueType::Bool,
                Value::String(_) => ValueType::String,
                Value::Bytes(_) => ValueType::Bytes,
                Value::Array(_) => ValueType::Array,
                Value::Map(_) => ValueType::Map,
                Value::Callable(_) => ValueType::Callable,
            })
            .collect()
    }

    pub(super) fn active_local_callable_prototypes(&self) -> Option<Vec<Option<u32>>> {
        let base = self.active_local_base();
        let mut prototypes = Vec::with_capacity(self.instance.locals.len().saturating_sub(base));
        for (offset, value) in self.instance.locals[base..].iter().enumerate() {
            let prototype_id = if let Some(cell) = self.instance.capture_cells.get(&(base + offset))
            {
                let value = cell.lock().ok()?;
                inline_compatible_callable_prototype(&value)
            } else {
                inline_compatible_callable_prototype(value)
            };
            prototypes.push(prototype_id);
        }
        Some(prototypes)
    }

    pub(super) fn active_frame_has_shared_capture_cells(&self) -> bool {
        if self.instance.shared_capture_slots.is_empty() {
            return false;
        }
        let Some(frame) = self.instance.execution_frames.last() else {
            return false;
        };
        let base = frame.local_base;
        let Some(end) = base.checked_add(frame.local_count) else {
            return false;
        };
        self.instance
            .shared_capture_slots
            .iter()
            .any(|absolute| base <= *absolute && *absolute < end)
    }

    fn script_frame_depth(&self) -> usize {
        self.instance
            .execution_frames
            .iter()
            .filter(|frame| frame.prototype_id.is_some())
            .count()
    }

    /// Recomputes `call_depth`, which is also the map-iterator frame index.
    ///
    /// Every live fragment-entry level adds one extra index above the plain
    /// script depth. The host body of a dispatch bumped `call_depth` by one for
    /// its own iterator frame, so a fragment that used the plain script depth
    /// would land exactly on that frame and mutate the in-flight host iterator.
    /// Each suspended fragment level therefore owns one reserved index, and all
    /// frames it runs sit above the host's frame.
    fn sync_call_depth(&mut self) {
        self.instance.call_depth = self
            .script_frame_depth()
            .saturating_add(self.instance.fragment_call_depth);
    }

    #[inline(always)]
    fn absolute_local_index(&self, index: u8) -> VmResult<usize> {
        let absolute = self
            .active_local_base()
            .checked_add(index as usize)
            .ok_or(VmError::InvalidLocal(index))?;
        self.instance
            .locals
            .get(absolute)
            .map(|_| absolute)
            .ok_or(VmError::InvalidLocal(index))
    }

    #[inline(always)]
    fn load_local_value(&self, index: u8) -> VmResult<Value> {
        let absolute = self.absolute_local_index(index)?;
        if self.instance.capture_cells.is_empty() {
            return Ok(self.instance.locals[absolute].clone());
        }
        self.load_local_value_with_captures(absolute, index)
    }

    #[cold]
    #[inline(never)]
    fn load_local_value_with_captures(&self, absolute: usize, index: u8) -> VmResult<Value> {
        if let Some(cell) = self.instance.capture_cells.get(&absolute) {
            return cell
                .lock()
                .map(|value| value.clone())
                .map_err(|_| VmError::InvalidFrameState("capture cell lock is poisoned"));
        }
        self.instance
            .locals
            .get(absolute)
            .cloned()
            .ok_or(VmError::InvalidLocal(index))
    }

    #[inline(always)]
    pub(super) fn local_numeric_value(&self, index: u8) -> Option<NumericValue> {
        let absolute = self.absolute_local_index(index).ok()?;
        if self.instance.capture_cells.is_empty() {
            return match self.instance.locals.get(absolute)? {
                Value::Int(value) => Some(NumericValue::Int(*value)),
                Value::Float(value) => Some(NumericValue::Float(*value)),
                _ => None,
            };
        }
        self.local_numeric_value_with_captures(absolute)
    }

    #[cold]
    #[inline(never)]
    fn local_numeric_value_with_captures(&self, absolute: usize) -> Option<NumericValue> {
        let captured = self
            .instance
            .capture_cells
            .get(&absolute)
            .and_then(|cell| cell.lock().ok().map(|value| value.clone()));
        match captured
            .as_ref()
            .or_else(|| self.instance.locals.get(absolute))?
        {
            Value::Int(value) => Some(NumericValue::Int(*value)),
            Value::Float(value) => Some(NumericValue::Float(*value)),
            _ => None,
        }
    }

    pub fn drop_contract_event_count(&self) -> u64 {
        self.instance.drop_contract_events
    }

    pub fn set_drop_contract_events_enabled(&mut self, enabled: bool) {
        if self.instance.drop_contract_events_enabled != enabled {
            self.disconnect_native_regions();
            self.engine.invalidate_codegen_caches();
        }
        self.instance.drop_contract_events_enabled = enabled;
        if !enabled {
            self.instance.drop_contract_events = 0;
        }
    }

    pub fn drop_contract_events_enabled(&self) -> bool {
        self.instance.drop_contract_events_enabled
    }

    fn interruption_mode_conflict(&self, requested: InterruptMode) -> VmError {
        VmError::InterruptionModeConflict {
            active: self.run_ctx.interrupt_mode.label(),
            requested: requested.label(),
        }
    }

    fn reset_interrupt_countdown(&mut self) {
        self.run_ctx.reset_interrupt_countdown();
    }

    pub fn run(&mut self) -> VmResult<VmStatus> {
        self.ensure_scope_ready()?;
        let status = match self.run_internal(None, true) {
            Ok(status) => status,
            Err(error) => {
                let cleanup = self.abort_callable_stream_on_run_error();
                return Err(preserve_stream_cleanup(error, cleanup));
            }
        };
        self.resume_callable_stream_after_run(status)
    }

    pub fn run_with_debugger(
        &mut self,
        debugger: &mut crate::debugger::Debugger,
    ) -> VmResult<VmStatus> {
        self.ensure_scope_ready()?;
        let status = match self.run_internal(Some(debugger), false) {
            Ok(status) => status,
            Err(error) => {
                let cleanup = self.abort_callable_stream_on_run_error();
                return Err(preserve_stream_cleanup(error, cleanup));
            }
        };
        self.resume_callable_stream_after_run(status)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // Abrupt teardown is cancel-only. HostRuntime/ExecutionScope drop issue
        // immediate cancellation and process kill requests without polling any
        // future, entering a runtime, or waiting for worker/process quiescence.
        // Embedders that require deterministic cleanup and child reaping must
        // complete explicit close/reset before dropping the VM.
        self.host
            .cancel_submitted_host_ops(crate::vm::operation::OperationCancelReason::VmDrop);
        self.instance.drop_cleanup();
    }
}

impl Vm {
    pub(super) fn pop_value(&mut self) -> VmResult<Value> {
        self.instance.stack.pop().ok_or(VmError::StackUnderflow)
    }

    pub(crate) fn bind_callable_value(
        &mut self,
        prototype_id: u32,
        captures: Vec<Value>,
    ) -> VmResult<Value> {
        let prototype = self
            .program
            .callable_prototypes
            .get(prototype_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        if captures.len() != prototype.capture_slots.len()
            || captures.len() != prototype.capture_modes.len()
            || captures.len() != prototype.capture_source_slots.len()
        {
            return Err(VmError::InvalidFrameState(
                "callable capture layout mismatch",
            ));
        }
        let active_base = self.active_local_base();
        let mut cells = Vec::with_capacity(captures.len());
        for (((value, source), target), mode) in captures
            .into_iter()
            .zip(&prototype.capture_source_slots)
            .zip(&prototype.capture_slots)
            .zip(&prototype.capture_modes)
        {
            let self_capture = prototype.self_slot == Some(*target);
            let cell = if !self_capture
                && matches!(
                    mode,
                    crate::CaptureBindingMode::Borrow | crate::CaptureBindingMode::BorrowMut
                ) {
                let absolute = active_base
                    .checked_add(usize::from(*source))
                    .ok_or(VmError::InvalidFrameState("capture source slot overflow"))?;
                if absolute >= self.instance.locals.len() {
                    return Err(VmError::InvalidFrameState(
                        "capture source exceeds active frame locals",
                    ));
                }
                let cell = self
                    .instance
                    .capture_cells
                    .entry(absolute)
                    .or_insert_with(|| Arc::new(Mutex::new(value)))
                    .clone();
                self.instance.shared_capture_slots.insert(absolute);
                self.instance.locals[absolute] = cell
                    .lock()
                    .map_err(|_| VmError::InvalidFrameState("capture cell lock is poisoned"))?
                    .clone();
                cell
            } else {
                Arc::new(Mutex::new(value))
            };
            cells.push(cell);
        }
        let env = if prototype.kind == crate::CallableKind::Closure || !cells.is_empty() {
            Some(Arc::new(crate::CallableEnvironment {
                cells: Mutex::new(cells),
            }))
        } else {
            None
        };
        let callable = Arc::new(CallableValue {
            prototype_id,
            kind: prototype.kind,
            env,
        });
        callable_maintenance::register(
            &mut self.instance.owned_callables,
            &mut self.host.module_state_store,
            Arc::downgrade(&callable),
        );
        self.certify_capture_cells(&callable);
        Ok(Value::Callable(callable))
    }

    fn execute_call_value(
        &mut self,
        argc: u8,
        call_site_ip: Option<usize>,
        inherit_callables: bool,
    ) -> VmResult<ExecOutcome> {
        let operand_count = argc as usize + 1;
        if self.instance.stack.len() < operand_count {
            return Err(VmError::StackUnderflow);
        }
        let operand_stack_base = self.instance.stack.len() - operand_count;
        let mut operands = self.instance.stack.split_off(operand_stack_base);
        let callee = operands.remove(0);
        let Value::Callable(callable) = callee else {
            return Err(VmError::InvalidCallable);
        };
        let prototype_id = callable.prototype_id;
        let continuation = FrameContinuation::ResumeBytecode {
            return_ip: self.instance.ip,
        };
        self.enter_script_frame(
            prototype_id,
            Some(callable),
            operands,
            operand_stack_base,
            call_site_ip,
            continuation,
            inherit_callables,
        )
    }

    /// Execute a static `CallScript(prototype_id, argc)` instruction.
    ///
    /// The operands are split off the stack and the frame is entered through
    /// the shared [`Self::enter_script_frame`] helper with no callable value:
    /// `CallScript` can never supply a callable environment, so capture- or
    /// self-requiring prototypes are rejected there with a typed error.
    fn execute_call_script(
        &mut self,
        prototype_id: u32,
        argc: u8,
        call_ip: usize,
    ) -> VmResult<ExecOutcome> {
        let operand_count = argc as usize;
        if self.instance.stack.len() < operand_count {
            return Err(VmError::StackUnderflow);
        }
        let operand_stack_base = self.instance.stack.len() - operand_count;
        let operands = self.instance.stack.split_off(operand_stack_base);
        let continuation = FrameContinuation::ResumeBytecode {
            return_ip: self.instance.ip,
        };
        self.enter_script_frame(
            prototype_id,
            None,
            operands,
            operand_stack_base,
            Some(call_ip),
            continuation,
            true,
        )
    }

    /// Shared script-frame entry for `CallValue` and `CallScript`.
    ///
    /// Enters a callable frame from `(prototype_id, optional callable value,
    /// operands, continuation)`. `CallValue` passes the runtime callable
    /// value, which carries the environment and provides the self binding;
    /// `CallScript` passes `None` and must only reach environment-free
    /// function prototypes. The helper preserves arity validation, schema
    /// checks, depth limits, interruption ticks, the return continuation,
    /// operand stack cleanup, root callable binding initialization, capture
    /// cell wiring, and self-slot binding.
    fn enter_script_frame(
        &mut self,
        prototype_id: u32,
        callable: Option<Arc<CallableValue>>,
        operands: Vec<Value>,
        operand_stack_base: usize,
        call_site_ip: Option<usize>,
        continuation: FrameContinuation,
        inherit_callables: bool,
    ) -> VmResult<ExecOutcome> {
        let prototype = self
            .program
            .callable_prototypes
            .get(prototype_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        if prototype.frame_local_count > MAX_FRAME_LOCAL_COUNT {
            return Err(VmError::FrameAllocationLimit {
                requested: prototype.frame_local_count,
                limit: MAX_FRAME_LOCAL_COUNT,
            });
        }
        // A call without a runtime callable value (`CallScript`) cannot
        // populate capture cells or bind the function's self identity.
        if callable.is_none()
            && (!prototype.capture_slots.is_empty() || prototype.self_slot.is_some())
        {
            return Err(VmError::CallScriptRequiresEnvironment(prototype_id));
        }
        if prototype.arity != operands.len() as u8 {
            return Err(VmError::CallableArityMismatch {
                prototype_id,
                expected: prototype.arity,
                got: operands.len() as u8,
            });
        }
        if let Some(crate::compiler::TypeSchema::Callable { params, .. }) = &prototype.schema {
            if params.len() != operands.len() {
                return Err(VmError::TypeMismatch("callable argument schema"));
            }
            for (schema, value) in params.iter().zip(&operands) {
                if let Err(error) = validate_value_against_type_schema(
                    value,
                    schema,
                    self.host.execution_scope.resources(),
                    true,
                    NamedStructLookup {
                        host: &self.host.named_struct_schemas,
                        guest: &self.program.named_struct_decls,
                    },
                ) {
                    return Err(map_callable_schema_error(error, "callable argument schema"));
                }
            }
        }

        match prototype.target {
            CallableTarget::ScriptFunction(function_id) => {
                if let Some(call_ip) = call_site_ip {
                    self.engine.jit.observe_script_call_target(
                        self.active_frame_key(),
                        call_ip,
                        prototype_id,
                    );
                }
                if self.instance.call_depth >= self.instance.max_script_call_depth {
                    return Err(VmError::CallStackOverflow {
                        limit: self.instance.max_script_call_depth,
                    });
                }
                let function = self
                    .program
                    .script_functions
                    .get(function_id as usize)
                    .cloned()
                    .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
                if prototype.parameter_slots.len() != operands.len() {
                    return Err(VmError::CallableArityMismatch {
                        prototype_id,
                        expected: prototype.parameter_slots.len() as u8,
                        got: operands.len() as u8,
                    });
                }
                let local_count = prototype.frame_local_count;
                let local_base = self.instance.locals.len();
                let local_end = checked_frame_end(local_base, local_count)?;
                let inherited_callables = if inherit_callables {
                    if let Some(frame) = self.instance.execution_frames.last() {
                        let frame_end = frame
                            .local_base
                            .checked_add(frame.local_count)
                            .ok_or(VmError::InvalidFrameState("local frame range overflow"))?;
                        let locals = self
                            .instance
                            .locals
                            .get(frame.local_base..frame_end)
                            .ok_or(VmError::InvalidFrameState(
                                "active local frame range is invalid",
                            ))?;
                        locals
                            .iter()
                            .enumerate()
                            .filter(|(_, value)| matches!(value, Value::Callable(_)))
                            .map(|(slot, value)| (slot, value.clone()))
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                self.instance.locals.resize(local_end, Value::Null);
                for binding in root_callable_bindings_for(&self.program, prototype_id) {
                    let relative = binding.local_slot as usize;
                    if relative >= local_count {
                        return Err(VmError::InvalidFrameState(
                            "root callable binding is outside the script frame",
                        ));
                    }
                    let kind = self
                        .program
                        .callable_prototypes
                        .get(binding.prototype_id as usize)
                        .map(|prototype| prototype.kind)
                        .ok_or(VmError::InvalidCallablePrototype(binding.prototype_id))?;
                    let callable = Arc::new(CallableValue {
                        prototype_id: binding.prototype_id,
                        kind,
                        env: None,
                    });
                    callable_maintenance::register(
                        &mut self.instance.owned_callables,
                        &mut self.host.module_state_store,
                        Arc::downgrade(&callable),
                    );
                    self.instance.locals[local_base + relative] = Value::Callable(callable);
                }
                for (slot, value) in inherited_callables {
                    if slot < local_count {
                        self.instance.locals[local_base + slot] = value;
                    }
                }
                for (slot, argument) in prototype.parameter_slots.iter().zip(operands) {
                    let relative = *slot as usize;
                    if relative >= local_count {
                        return Err(VmError::InvalidFrameState(
                            "parameter slot is outside the script frame",
                        ));
                    }
                    self.instance.locals[local_base + relative] = argument;
                }
                if let Some(environment) =
                    callable.as_ref().and_then(|callable| callable.env.as_ref())
                {
                    let cells = environment
                        .cells
                        .lock()
                        .map_err(|_| VmError::InvalidFrameState("poisoned callable environment"))?;
                    if cells.len() != prototype.capture_slots.len() {
                        return Err(VmError::InvalidFrameState(
                            "callable environment layout mismatch",
                        ));
                    }
                    for ((slot, mode), cell) in prototype
                        .capture_slots
                        .iter()
                        .zip(&prototype.capture_modes)
                        .zip(cells.iter())
                    {
                        let relative = *slot as usize;
                        if relative >= local_count {
                            return Err(VmError::InvalidFrameState(
                                "capture slot is outside the script frame",
                            ));
                        }
                        let absolute = local_base + relative;
                        self.instance.locals[absolute] = cell
                            .lock()
                            .map_err(|_| {
                                VmError::InvalidFrameState("capture cell lock is poisoned")
                            })?
                            .clone();
                        if prototype.self_slot != Some(*slot) {
                            self.instance.capture_cells.insert(absolute, cell.clone());
                            if matches!(
                                mode,
                                crate::CaptureBindingMode::Borrow
                                    | crate::CaptureBindingMode::BorrowMut
                            ) {
                                self.instance.shared_capture_slots.insert(absolute);
                            }
                        }
                    }
                }
                self.certify_capture_frame(local_base, callable.as_ref(), prototype_id);
                if let Some(slot) = prototype.self_slot {
                    let relative = slot as usize;
                    if relative >= local_count {
                        return Err(VmError::InvalidFrameState(
                            "self slot is outside the script frame",
                        ));
                    }
                    let Some(callable) = callable else {
                        return Err(VmError::InvalidFrameState(
                            "self slot requires a callable value",
                        ));
                    };
                    self.instance.locals[local_base + relative] = Value::Callable(callable.clone());
                }
                self.instance.execution_frames.push(ExecutionFrame {
                    continuation,
                    operand_stack_base,
                    local_base,
                    local_count,
                    prototype_id: Some(prototype_id),
                });
                self.instance.active_local_base_cache = local_base;
                self.instance.active_operand_stack_base_cache = operand_stack_base;
                self.sync_call_depth();
                self.instance.ip = function.entry_ip as usize;
                self.charge_interrupt_tick()?;
                Ok(ExecOutcome::Continue)
            }
            CallableTarget::HostImport(import_index) => {
                let Some(callable) = callable else {
                    // `CallScript` is a static script-function call and must
                    // never route a host-import prototype to the host path.
                    return Err(VmError::InvalidCallablePrototype(prototype_id));
                };
                let argc = operands.len() as u8;
                self.instance.stack.extend(operands);
                let call_ip = self.instance.ip.saturating_sub(2);
                match self.execute_host_call(import_index, argc, call_ip)? {
                    HostCallExecOutcome::Returned => Ok(ExecOutcome::Continue),
                    HostCallExecOutcome::Halted => Ok(ExecOutcome::Halted),
                    HostCallExecOutcome::Yielded => {
                        self.instance
                            .stack
                            .insert(operand_stack_base, Value::Callable(callable.clone()));
                        Ok(ExecOutcome::Yielded)
                    }
                    HostCallExecOutcome::Pending(op_id) => Ok(ExecOutcome::Waiting(op_id)),
                }
            }
        }
    }

    fn close_ret_owned_resources(&mut self, ret_site: usize) -> VmResult<()> {
        let Some(plan) = self
            .program
            .ret_cleanups
            .iter()
            .find(|plan| plan.site as usize == ret_site)
            .cloned()
        else {
            return Ok(());
        };
        if !ret_cleanup_site_is_boundary(&self.program.code, ret_site) {
            return Err(VmError::InvalidFrameState(
                "cleanup site is not a Ret instruction",
            ));
        }
        let frame = self
            .instance
            .execution_frames
            .last()
            .ok_or(VmError::InvalidFrameState(
                "cleanup frame is missing before resource close",
            ))?;
        for local in &plan.locals {
            if local.slot as usize >= frame.local_count {
                return Err(VmError::InvalidFrameState(
                    "cleanup local is outside the active frame",
                ));
            }
            let absolute = frame
                .local_base
                .checked_add(local.slot as usize)
                .ok_or(VmError::InvalidFrameState("cleanup local frame overflow"))?;
            if self.instance.capture_cells.contains_key(&absolute)
                || self.instance.shared_capture_slots.contains(&absolute)
            {
                return Err(VmError::InvalidFrameState(
                    "cleanup plan targets a persistent capture",
                ));
            }
        }
        let return_schema = frame.prototype_id.and_then(|prototype_id| {
            self.program
                .callable_prototypes
                .get(prototype_id as usize)
                .and_then(|prototype| prototype.schema.as_ref())
                .and_then(|schema| match schema {
                    crate::compiler::TypeSchema::Callable { result, .. } => {
                        Some(result.as_ref().clone())
                    }
                    _ => None,
                })
        });
        let return_value = if self.instance.stack.len() > frame.operand_stack_base {
            self.instance.stack.last().cloned()
        } else {
            None
        };
        let lookup = NamedStructLookup {
            host: &self.host.named_struct_schemas,
            guest: &self.program.named_struct_decls,
        };
        let mut cleanup_nodes = 0usize;
        let mut protected = HashSet::new();
        if let (Some(schema), Some(value)) = (return_schema, return_value) {
            let mut returned = Vec::new();
            collect_ret_resource_handles(
                &value,
                &schema,
                lookup,
                &mut cleanup_nodes,
                &mut returned,
            )?;
            for (raw, _) in returned {
                protected.insert(raw);
            }
        }
        let mut pending = Vec::new();
        for local in &plan.locals {
            let index = u8::try_from(local.slot).map_err(|_| VmError::InvalidLocal(0))?;
            let value = self.load_local_value(index)?;
            collect_ret_resource_handles(
                &value,
                &local.schema,
                lookup,
                &mut cleanup_nodes,
                &mut pending,
            )?;
        }
        let mut seen = HashSet::new();
        let mut validated = Vec::with_capacity(pending.len());
        for (raw, key) in pending {
            if !seen.insert(raw) {
                return Err(VmError::InvalidFrameState(
                    "cleanup plan has duplicate resource ownership",
                ));
            }
            if protected.contains(&raw) {
                return Err(VmError::InvalidFrameState(
                    "cleanup plan overlaps the returned resource graph",
                ));
            }
            let handle = crate::ResourceHandle::from_raw(raw)
                .map_err(|error| VmError::ExecutionScope(ExecutionScopeError::Resource(error)))?;
            validated.push((handle, key));
        }
        {
            let table = self.execution_scope().resources();
            for (handle, key) in &validated {
                table
                    .validate_resource_type_key(*handle, key)
                    .map_err(|error| {
                        VmError::ExecutionScope(ExecutionScopeError::Resource(error))
                    })?;
            }
        }
        let mut first_error = None;
        for (handle, key) in validated {
            if let Err(error) = self
                .execution_scope()
                .resources_mut()
                .close_erased_open_slot(handle, &key, crate::ResourceCloseReason::Parent)
                && first_error.is_none()
            {
                first_error = Some(VmError::ExecutionScope(ExecutionScopeError::Resource(
                    error,
                )));
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    fn complete_active_frame(&mut self, ret_site: usize) -> VmResult<ExecOutcome> {
        self.close_ret_owned_resources(ret_site)?;
        let frame = self
            .instance
            .execution_frames
            .pop()
            .ok_or(VmError::InvalidFrameState("missing active frame"))?;
        self.release_capture_frame(frame.local_base);
        self.instance.active_local_base_cache = self
            .instance
            .execution_frames
            .last()
            .map(|frame| frame.local_base)
            .unwrap_or(0);
        self.instance.active_operand_stack_base_cache = self
            .instance
            .execution_frames
            .last()
            .map(|frame| frame.operand_stack_base)
            .unwrap_or(0);
        if self.instance.stack.len() < frame.operand_stack_base {
            return Err(VmError::InvalidFrameState(
                "operand stack is below the active frame base",
            ));
        }
        if matches!(frame.continuation, FrameContinuation::Halt) {
            self.sync_call_depth();
            return Ok(ExecOutcome::Halted);
        }

        let result = if self.instance.stack.len() > frame.operand_stack_base {
            self.instance
                .stack
                .pop()
                .expect("stack length checked above")
        } else {
            Value::Null
        };
        while self.instance.stack.len() > frame.operand_stack_base {
            let value = self
                .instance
                .stack
                .pop()
                .expect("stack length checked above");
            self.drop_value_with_contract(value);
        }
        self.sync_call_depth();

        if frame.prototype_id.is_some() {
            let frame_end = checked_frame_end(frame.local_base, frame.local_count)?;
            self.instance
                .capture_cells
                .retain(|absolute, _| *absolute < frame.local_base || *absolute >= frame_end);
            self.instance
                .shared_capture_slots
                .retain(|absolute| *absolute < frame.local_base || *absolute >= frame_end);
        }

        if !matches!(frame.continuation, FrameContinuation::Halt) {
            let frame_end = frame
                .local_base
                .checked_add(frame.local_count)
                .ok_or(VmError::InvalidFrameState("local frame range overflow"))?;
            if frame_end != self.instance.locals.len() {
                return Err(VmError::InvalidFrameState(
                    "active local frame does not end at the local stack tail",
                ));
            }
            let drained = self
                .instance
                .locals
                .drain(frame.local_base..)
                .collect::<Vec<_>>();
            for value in drained {
                self.drop_value_with_contract(value);
            }
        }

        if let Some(prototype_id) = frame.prototype_id
            && let Some(crate::compiler::TypeSchema::Callable { result: schema, .. }) = self
                .program
                .callable_prototypes
                .get(prototype_id as usize)
                .and_then(|prototype| prototype.schema.as_ref())
            && let Err(error) = validate_value_against_type_schema(
                &result,
                schema,
                self.host.execution_scope.resources(),
                true,
                NamedStructLookup {
                    host: &self.host.named_struct_schemas,
                    guest: &self.program.named_struct_decls,
                },
            )
        {
            self.drop_value_with_contract(result);
            return Err(map_callable_schema_error(error, "callable return schema"));
        }

        match frame.continuation {
            FrameContinuation::Halt => {
                self.instance.stack.push(result);
                Ok(ExecOutcome::Halted)
            }
            FrameContinuation::ResumeBytecode { return_ip } => {
                self.instance.ip = return_ip;
                self.instance.stack.push(result);
                Ok(ExecOutcome::Continue)
            }
            FrameContinuation::ReturnToHost => {
                self.instance.host_return = Some(result);
                Ok(ExecOutcome::Halted)
            }
        }
    }

    pub(super) fn can_fuse_call_ret_pattern(&self) -> bool {
        let code = &self.program.code;
        self.instance.ip < code.len() && code[self.instance.ip] == OpCode::Ret as u8
    }

    pub(super) fn clear_stack_with_drop_contract(&mut self) {
        let drained = std::mem::take(&mut self.instance.stack);
        for value in drained {
            self.drop_value_with_contract(value);
        }
    }

    pub(super) fn clear_locals_with_drop_contract(&mut self) {
        for slot in 0..self.instance.locals.len() {
            let previous = std::mem::replace(&mut self.instance.locals[slot], Value::Null);
            self.drop_value_with_contract(previous);
        }
    }

    pub(super) fn drop_value_with_contract(&mut self, value: Value) {
        if self.instance.drop_contract_events_enabled {
            self.count_value_drop_contract(&value);
        }
    }

    pub(super) fn count_value_drop_contract(&mut self, value: &Value) {
        match value {
            Value::Null => {}
            Value::Array(values) => {
                self.instance.drop_contract_events =
                    self.instance.drop_contract_events.saturating_add(1);
                for item in values.iter() {
                    self.count_value_drop_contract(item);
                }
            }
            Value::Map(entries) => {
                self.instance.drop_contract_events =
                    self.instance.drop_contract_events.saturating_add(1);
                for (key, value) in entries.iter() {
                    self.count_value_drop_contract(key);
                    self.count_value_drop_contract(value);
                }
            }
            Value::Int(_)
            | Value::Float(_)
            | Value::Bool(_)
            | Value::String(_)
            | Value::Bytes(_)
            | Value::Callable(_) => {
                self.instance.drop_contract_events =
                    self.instance.drop_contract_events.saturating_add(1);
            }
        }
    }

    #[inline(always)]
    pub(in crate::vm) fn charge_interrupt_tick(&mut self) -> VmResult<()> {
        match self.run_ctx.interrupt_mode {
            InterruptMode::None => Ok(()),
            InterruptMode::Fuel => self.charge_fuel_tick(),
            InterruptMode::Epoch => self.charge_epoch_tick(),
        }
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub(in crate::vm) fn charge_aot_call_boundary_interrupt(&mut self) -> VmResult<()> {
        match self.run_ctx.interrupt_mode {
            InterruptMode::None => Ok(()),
            InterruptMode::Fuel => self.charge_fuel(1),
            InterruptMode::Epoch => {
                let current = self.current_epoch();
                if current >= self.run_ctx.epoch_deadline {
                    return Err(VmError::EpochDeadlineReached {
                        current,
                        deadline: self.run_ctx.epoch_deadline,
                    });
                }
                Ok(())
            }
        }
    }

    pub(super) fn peek_value(&self) -> VmResult<&Value> {
        self.instance.stack.last().ok_or(VmError::StackUnderflow)
    }

    pub(super) fn pop_int(&mut self) -> VmResult<i64> {
        self.pop_value()?.as_int()
    }

    pub(super) fn pop_numeric(&mut self) -> VmResult<NumericValue> {
        self.pop_value()?.as_numeric()
    }

    pub(super) fn pop_bool(&mut self) -> VmResult<bool> {
        self.pop_value()?.as_bool()
    }

    pub(super) fn pop_float_exact(&mut self) -> VmResult<f64> {
        match self.pop_value()? {
            Value::Float(value) => Ok(value),
            _ => Err(VmError::TypeMismatch("float")),
        }
    }

    #[inline(always)]
    pub(super) fn operand_type_hint(&self, ip: usize) -> PackedOperandTypes {
        self.engine
            .operand_type_hints
            .as_deref()
            .map_or(NO_OPERAND_TYPE_HINT, |hints| hints[ip])
    }

    #[inline(always)]
    pub(super) fn operand_value_types(&self, ip: usize) -> (ValueType, ValueType) {
        unpack_operand_types(self.operand_type_hint(ip))
    }

    #[inline(always)]
    pub(super) fn local_type_hint(&self, index: u8) -> ValueType {
        self.program
            .type_map
            .as_ref()
            .and_then(|type_map| type_map.local_types.get(index as usize))
            .copied()
            .unwrap_or(ValueType::Unknown)
    }

    #[inline(always)]
    pub(super) fn record_local_type_hint_hit(&mut self) {
        self.instance.local_type_hint_hit_count =
            self.instance.local_type_hint_hit_count.saturating_add(1);
    }

    #[inline(always)]
    pub(super) fn record_scalar_superinstruction(&mut self) {
        self.instance.scalar_superinstruction_count = self
            .instance
            .scalar_superinstruction_count
            .saturating_add(1);
    }

    #[inline(always)]
    pub(super) fn record_typed_builtin_fast_path(&mut self) {
        self.instance.typed_builtin_fast_path_count = self
            .instance
            .typed_builtin_fast_path_count
            .saturating_add(1);
    }

    #[inline(always)]
    pub(super) fn record_projection_fast_path(&mut self) {
        self.instance.projection_fast_path_count =
            self.instance.projection_fast_path_count.saturating_add(1);
    }

    #[inline(always)]
    pub(super) fn record_generic_builtin_call(&mut self) {
        self.instance.generic_builtin_call_count =
            self.instance.generic_builtin_call_count.saturating_add(1);
    }

    #[inline(always)]
    fn record_operand_hint_hit(&mut self) {
        self.instance.operand_hint_hit_count =
            self.instance.operand_hint_hit_count.saturating_add(1);
    }

    #[inline(always)]
    fn record_operand_hint_miss(&mut self) {
        self.instance.operand_hint_miss_count =
            self.instance.operand_hint_miss_count.saturating_add(1);
    }

    #[inline(always)]
    pub(super) fn unary_not_op(&mut self) -> VmResult<()> {
        let value = self.pop_bool()?;
        self.instance.stack.push(Value::Bool(!value));
        Ok(())
    }

    pub(super) fn int_add_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        self.instance.stack.push(Value::Int(lhs.wrapping_add(rhs)));
        Ok(())
    }

    pub(super) fn float_add_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_float_exact()?;
        let lhs = self.pop_float_exact()?;
        self.instance.stack.push(Value::Float(lhs + rhs));
        Ok(())
    }

    pub(super) fn string_concat_op(&mut self) -> VmResult<()> {
        let rhs = match self.pop_value()? {
            Value::String(value) => value,
            _ => return Err(VmError::TypeMismatch("string")),
        };
        let lhs = match self.pop_value()? {
            Value::String(value) => value,
            _ => return Err(VmError::TypeMismatch("string")),
        };
        let mut out = String::with_capacity(lhs.len() + rhs.len());
        out.push_str(lhs.as_str());
        out.push_str(rhs.as_str());
        self.instance.stack.push(Value::string(out));
        Ok(())
    }

    pub(super) fn bytes_concat_op(&mut self) -> VmResult<()> {
        let rhs = match self.pop_value()? {
            Value::Bytes(value) => value,
            _ => return Err(VmError::TypeMismatch("bytes")),
        };
        let lhs = match self.pop_value()? {
            Value::Bytes(value) => value,
            _ => return Err(VmError::TypeMismatch("bytes")),
        };
        let mut out = crate::bytecode::unwrap_or_clone_shared(lhs);
        out.extend(crate::bytecode::unwrap_or_clone_shared(rhs));
        self.instance.stack.push(Value::bytes(out));
        Ok(())
    }

    pub(super) fn int_binary_numeric_op(
        &mut self,
        op: impl FnOnce(i64, i64) -> VmResult<i64>,
    ) -> VmResult<()> {
        let rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        self.instance.stack.push(Value::Int(op(lhs, rhs)?));
        Ok(())
    }

    pub(super) fn float_binary_numeric_op(
        &mut self,
        op: impl FnOnce(f64, f64) -> VmResult<f64>,
    ) -> VmResult<()> {
        let rhs = self.pop_float_exact()?;
        let lhs = self.pop_float_exact()?;
        self.instance.stack.push(Value::Float(op(lhs, rhs)?));
        Ok(())
    }

    pub(super) fn int_neg_op(&mut self) -> VmResult<()> {
        let value = self.pop_int()?;
        self.instance.stack.push(Value::Int(value.wrapping_neg()));
        Ok(())
    }

    pub(super) fn float_neg_op(&mut self) -> VmResult<()> {
        let value = self.pop_float_exact()?;
        self.instance.stack.push(Value::Float(-value));
        Ok(())
    }

    pub(super) fn int_eq_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        self.instance.stack.push(Value::Bool(lhs == rhs));
        Ok(())
    }

    pub(super) fn float_eq_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_float_exact()?;
        let lhs = self.pop_float_exact()?;
        self.instance.stack.push(Value::Bool(lhs == rhs));
        Ok(())
    }

    pub(super) fn bool_eq_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_bool()?;
        let lhs = self.pop_bool()?;
        self.instance.stack.push(Value::Bool(lhs == rhs));
        Ok(())
    }

    pub(super) fn string_eq_op(&mut self) -> VmResult<()> {
        let rhs = match self.pop_value()? {
            Value::String(value) => value,
            _ => return Err(VmError::TypeMismatch("string")),
        };
        let lhs = match self.pop_value()? {
            Value::String(value) => value,
            _ => return Err(VmError::TypeMismatch("string")),
        };
        self.instance.stack.push(Value::Bool(lhs == rhs));
        Ok(())
    }

    pub(super) fn null_eq_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_value()?;
        let lhs = self.pop_value()?;
        match (lhs, rhs) {
            (Value::Null, Value::Null) => {
                self.instance.stack.push(Value::Bool(true));
                Ok(())
            }
            _ => Err(VmError::TypeMismatch("null")),
        }
    }

    pub(super) fn int_compare_op(&mut self, op: impl FnOnce(i64, i64) -> bool) -> VmResult<()> {
        let rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        self.instance.stack.push(Value::Bool(op(lhs, rhs)));
        Ok(())
    }

    pub(super) fn float_compare_op(&mut self, op: impl FnOnce(f64, f64) -> bool) -> VmResult<()> {
        let rhs = self.pop_float_exact()?;
        let lhs = self.pop_float_exact()?;
        self.instance.stack.push(Value::Bool(op(lhs, rhs)));
        Ok(())
    }

    pub(super) fn binary_add_op(&mut self) -> VmResult<()> {
        let rhs = self.pop_value()?;
        let lhs = self.pop_value()?;
        match (lhs, rhs) {
            (Value::Int(lhs), Value::Int(rhs)) => {
                self.instance.stack.push(Value::Int(lhs.wrapping_add(rhs)))
            }
            (Value::Int(lhs), Value::Float(rhs)) => {
                self.instance.stack.push(Value::Float(lhs as f64 + rhs))
            }
            (Value::Float(lhs), Value::Int(rhs)) => {
                self.instance.stack.push(Value::Float(lhs + rhs as f64))
            }
            (Value::Float(lhs), Value::Float(rhs)) => {
                self.instance.stack.push(Value::Float(lhs + rhs))
            }
            (Value::String(lhs), Value::String(rhs)) => {
                let mut out = String::with_capacity(lhs.len() + rhs.len());
                out.push_str(lhs.as_str());
                out.push_str(rhs.as_str());
                self.instance.stack.push(Value::string(out));
            }
            (Value::Bytes(lhs), Value::Bytes(rhs)) => {
                let mut out = crate::bytecode::unwrap_or_clone_shared(lhs);
                out.extend(crate::bytecode::unwrap_or_clone_shared(rhs));
                self.instance.stack.push(Value::bytes(out));
            }
            (Value::Array(lhs), Value::Array(rhs)) => {
                let mut out = crate::bytecode::unwrap_or_clone_shared(lhs);
                out.extend(crate::bytecode::unwrap_or_clone_shared(rhs));
                self.instance.stack.push(Value::array(out));
            }
            _ => {
                return Err(VmError::TypeMismatch(
                    "number/string or bytes/bytes or array/array",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn binary_numeric_op(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> VmResult<i64>,
        float_op: impl FnOnce(f64, f64) -> VmResult<f64>,
    ) -> VmResult<()> {
        let rhs = self.pop_numeric()?;
        let lhs = self.pop_numeric()?;
        match (lhs, rhs) {
            (NumericValue::Int(lhs), NumericValue::Int(rhs)) => {
                self.instance.stack.push(Value::Int(int_op(lhs, rhs)?));
            }
            (lhs, rhs) => {
                let lhs = match lhs {
                    NumericValue::Int(v) => v as f64,
                    NumericValue::Float(v) => v,
                };
                let rhs = match rhs {
                    NumericValue::Int(v) => v as f64,
                    NumericValue::Float(v) => v,
                };
                self.instance.stack.push(Value::Float(float_op(lhs, rhs)?));
            }
        }
        Ok(())
    }

    pub(super) fn compare_numeric_op(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> bool,
        float_op: impl FnOnce(f64, f64) -> bool,
    ) -> VmResult<()> {
        let rhs = self.pop_numeric()?;
        let lhs = self.pop_numeric()?;
        let result = match (lhs, rhs) {
            (NumericValue::Int(lhs), NumericValue::Int(rhs)) => int_op(lhs, rhs),
            (lhs, rhs) => {
                let lhs = match lhs {
                    NumericValue::Int(v) => v as f64,
                    NumericValue::Float(v) => v,
                };
                let rhs = match rhs {
                    NumericValue::Int(v) => v as f64,
                    NumericValue::Float(v) => v,
                };
                float_op(lhs, rhs)
            }
        };
        self.instance.stack.push(Value::Bool(result));
        Ok(())
    }

    pub(super) fn pop_shift_amount(&mut self) -> VmResult<u32> {
        let value = self.pop_int()?;
        if !(0..=63).contains(&value) {
            return Err(VmError::InvalidShift(value));
        }
        Ok(value as u32)
    }

    // SSA synchronization is not a new guest write. Genuine native stores
    // invalidate capture authority at their original semantic instruction.
    pub(super) fn synchronize_native_local(&mut self, index: u8, value: Value) -> VmResult<()> {
        let absolute = self.absolute_local_index(index)?;
        if let Some(cell) = self.instance.capture_cells.get(&absolute).cloned() {
            if Self::value_references_capture_cell(&value, &cell, &mut HashSet::new())? {
                return Err(VmError::InvalidFrameState(
                    "callable capture ownership cycle is unsupported",
                ));
            }
            let previous = {
                let mut captured = cell
                    .lock()
                    .map_err(|_| VmError::InvalidFrameState("capture cell lock is poisoned"))?;
                std::mem::replace(&mut *captured, value.clone())
            };
            self.instance.locals[absolute] = value;
            self.drop_value_with_contract(previous);
            Ok(())
        } else {
            self.store_local_absolute_with_drop_contract(absolute, index, value)
        }
    }

    pub(super) fn note_native_semantic_local_write(&mut self, index: u8) -> VmResult<()> {
        let absolute = self.absolute_local_index(index)?;
        if let Some(cell) = self.instance.capture_cells.get(&absolute).cloned() {
            self.invalidate_capture_cell(&cell);
        }
        Ok(())
    }

    #[inline(always)]
    pub(super) fn store_local_with_drop_contract(
        &mut self,
        index: u8,
        value: Value,
    ) -> VmResult<()> {
        let absolute = self.absolute_local_index(index)?;
        self.store_local_absolute_with_drop_contract(absolute, index, value)
    }

    #[inline(always)]
    pub(super) fn store_local_absolute_with_drop_contract(
        &mut self,
        absolute: usize,
        index: u8,
        value: Value,
    ) -> VmResult<()> {
        if self.instance.capture_cells.is_empty() {
            let slot = self
                .instance
                .locals
                .get_mut(absolute)
                .ok_or(VmError::InvalidLocal(index))?;
            let previous = std::mem::replace(slot, value);
            self.drop_value_with_contract(previous);
            return Ok(());
        }
        self.store_local_with_captures(absolute, index, value)
    }

    #[cold]
    #[inline(never)]
    fn store_local_with_captures(
        &mut self,
        absolute: usize,
        index: u8,
        value: Value,
    ) -> VmResult<()> {
        if let Some(cell) = self.instance.capture_cells.get(&absolute).cloned() {
            if Self::value_references_capture_cell(&value, &cell, &mut HashSet::new())? {
                return Err(VmError::InvalidFrameState(
                    "callable capture ownership cycle is unsupported",
                ));
            }
            self.invalidate_capture_cell(&cell);
            let previous = {
                let mut captured = cell
                    .lock()
                    .map_err(|_| VmError::InvalidFrameState("capture cell lock is poisoned"))?;
                std::mem::replace(&mut *captured, value.clone())
            };
            self.instance.locals[absolute] = value;
            self.drop_value_with_contract(previous);
            return Ok(());
        }
        let slot = self
            .instance
            .locals
            .get_mut(absolute)
            .ok_or(VmError::InvalidLocal(index))?;
        let previous = std::mem::replace(slot, value);
        self.drop_value_with_contract(previous);
        Ok(())
    }

    fn value_references_capture_cell(
        value: &Value,
        target: &crate::bytecode::SharedCaptureCell,
        visited_cells: &mut HashSet<usize>,
    ) -> VmResult<bool> {
        match value {
            Value::Callable(callable) => {
                let Some(environment) = callable.env.as_ref() else {
                    return Ok(false);
                };
                let cells = environment.cells.lock().map_err(|_| {
                    VmError::InvalidFrameState("capture environment lock is poisoned")
                })?;
                for cell in cells.iter() {
                    if Arc::ptr_eq(cell, target) {
                        return Ok(true);
                    }
                    let identity = Arc::as_ptr(cell) as usize;
                    if visited_cells.insert(identity) {
                        let captured = cell.lock().map_err(|_| {
                            VmError::InvalidFrameState("capture cell lock is poisoned")
                        })?;
                        if Self::value_references_capture_cell(&captured, target, visited_cells)? {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
            Value::Array(values) => {
                for value in values.iter() {
                    if Self::value_references_capture_cell(value, target, visited_cells)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Map(values) => {
                for (key, value) in values.iter() {
                    if Self::value_references_capture_cell(key, target, visited_cells)?
                        || Self::value_references_capture_cell(value, target, visited_cells)?
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn detach_local_with_drop_contract(&mut self, index: u8) -> VmResult<()> {
        let absolute = self.absolute_local_index(index)?;
        if let Some(cell) = self.instance.capture_cells.get(&absolute).cloned() {
            self.invalidate_capture_cell(&cell);
        }
        self.instance.capture_cells.remove(&absolute);
        let slot = self
            .instance
            .locals
            .get_mut(absolute)
            .ok_or(VmError::InvalidLocal(index))?;
        let previous = std::mem::replace(slot, Value::Null);
        self.drop_value_with_contract(previous);
        Ok(())
    }

    pub(super) fn read_u8(&mut self) -> VmResult<u8> {
        if self.instance.ip >= self.program.code.len() {
            return Err(VmError::BytecodeBounds);
        }
        let value = self.program.code[self.instance.ip];
        self.instance.ip += 1;
        Ok(value)
    }

    pub(super) fn read_u16(&mut self) -> VmResult<u16> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub(super) fn read_u32(&mut self) -> VmResult<u32> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(super) fn read_bytes(&mut self, count: usize) -> VmResult<[u8; 4]> {
        if self.instance.ip + count > self.program.code.len() {
            return Err(VmError::BytecodeBounds);
        }
        let mut buf = [0u8; 4];
        buf[..count]
            .copy_from_slice(&self.program.code[self.instance.ip..self.instance.ip + count]);
        self.instance.ip += count;
        Ok(buf)
    }

    pub(super) fn jump_to(&mut self, target: usize) -> VmResult<()> {
        if target >= self.program.code.len() {
            return Err(VmError::BytecodeBounds);
        }
        if !self.program.function_regions.is_empty() {
            let active_prototype = self
                .instance
                .execution_frames
                .last()
                .and_then(|frame| frame.prototype_id);
            // Specialized callable prototypes may share a script function's
            // code region. Branch authority is that active function range in
            // both backends, not equality with the region's representative
            // prototype (which need not be the admitted specialization).
            let target_is_valid = if let Some(prototype_id) = active_prototype {
                self.program
                    .callable_prototypes
                    .get(prototype_id as usize)
                    .and_then(|prototype| match prototype.target {
                        CallableTarget::ScriptFunction(function_id) => {
                            self.program.script_functions.get(function_id as usize)
                        }
                        CallableTarget::HostImport(_) => None,
                    })
                    .is_some_and(|function| {
                        function.entry_ip as usize <= target && target < function.end_ip as usize
                    })
            } else {
                let target_prototype = self
                    .program
                    .function_regions
                    .iter()
                    .find(|region| {
                        region.start_ip as usize <= target && target < region.end_ip as usize
                    })
                    .and_then(|region| region.prototype_id);
                active_prototype == target_prototype
            };
            if !target_is_valid {
                return Err(VmError::InvalidBranchTarget { target });
            }
        }
        self.instance.ip = target;
        Ok(())
    }
}

impl Vm {
    pub(super) fn notify_debugger_status(
        &mut self,
        debugger: &mut Option<&mut crate::debugger::Debugger>,
        status: VmStatus,
    ) {
        if let Some(active_debugger) = debugger.as_deref_mut() {
            active_debugger.on_vm_status(self, status);
        }
    }

    pub(super) fn handle_debugger_error(
        &mut self,
        debugger: &mut Option<&mut crate::debugger::Debugger>,
        err: &VmError,
    ) -> bool {
        match err {
            VmError::OutOfFuel { .. } | VmError::EpochDeadlineReached { .. } => {
                if let Some(active_debugger) = debugger.as_deref_mut() {
                    return active_debugger.on_vm_error(self, err);
                }
                false
            }
            _ => false,
        }
    }

    #[inline(always)]
    pub(super) fn yielded_interrupt_reason(err: &VmError) -> Option<VmYieldReason> {
        match err {
            VmError::OutOfFuel { .. } => Some(VmYieldReason::Fuel),
            VmError::EpochDeadlineReached { .. } => Some(VmYieldReason::Epoch),
            _ => None,
        }
    }

    pub(super) fn outcome_to_status(outcome: ExecOutcome) -> Option<VmStatus> {
        match outcome {
            ExecOutcome::Continue => None,
            ExecOutcome::Halted => Some(VmStatus::Halted),
            ExecOutcome::Yielded => Some(VmStatus::Yielded),
            ExecOutcome::Waiting(op_id) => Some(VmStatus::Waiting(op_id)),
        }
    }

    pub(super) fn finish_outcome(
        &mut self,
        debugger: &mut Option<&mut crate::debugger::Debugger>,
        outcome: ExecOutcome,
    ) -> Option<VmStatus> {
        match outcome {
            ExecOutcome::Continue => {}
            ExecOutcome::Halted | ExecOutcome::Waiting(_) => self.instance.last_yield_reason = None,
            ExecOutcome::Yielded => {
                if self.instance.last_yield_reason.is_none() {
                    self.instance.last_yield_reason = Some(VmYieldReason::Host);
                }
            }
        }
        let status = Self::outcome_to_status(outcome)?;
        self.notify_debugger_status(debugger, status);
        Some(status)
    }

    pub(super) fn run_internal(
        &mut self,
        debugger: Option<&mut crate::debugger::Debugger>,
        allow_jit: bool,
    ) -> VmResult<VmStatus> {
        self.instance.run_depth = self.instance.run_depth.saturating_add(1);
        let result = self.run_internal_impl(debugger, allow_jit);
        self.instance.run_depth = self.instance.run_depth.saturating_sub(1);
        if result.is_err() {
            self.close_all_map_iterators();
        }
        result
    }

    fn run_fast_interpreter(&mut self, allow_jit: bool) -> VmResult<Option<VmStatus>> {
        loop {
            if self.instance.ip >= self.program.code.len() {
                return Err(VmError::BytecodeBounds);
            }
            let opcode = self.read_u8()?;
            let outcome = self.execute_interpreter_instruction(opcode, true)?;
            match outcome {
                ExecOutcome::Continue => {}
                ExecOutcome::Halted => {
                    self.instance.last_yield_reason = None;
                    return Ok(Some(VmStatus::Halted));
                }
                ExecOutcome::Yielded => {
                    if self.instance.last_yield_reason.is_none() {
                        self.instance.last_yield_reason = Some(VmYieldReason::Host);
                    }
                    return Ok(Some(VmStatus::Yielded));
                }
                ExecOutcome::Waiting(op_id) => {
                    self.instance.last_yield_reason = None;
                    return Ok(Some(VmStatus::Waiting(op_id)));
                }
            }
            if (opcode == OpCode::Call as u8 || opcode == OpCode::CallValue as u8)
                && (self.interruption_enabled()
                    || (allow_jit && (self.jit_config().enabled || self.has_aot_program())))
            {
                return Ok(None);
            }
        }
    }

    fn run_internal_impl(
        &mut self,
        mut debugger: Option<&mut crate::debugger::Debugger>,
        allow_jit: bool,
    ) -> VmResult<VmStatus> {
        self.ensure_call_bindings()?;
        self.sync_jit_non_yielding_host_imports();
        if let Some(waiting) = self.instance.waiting_host_op.as_ref() {
            self.instance.last_yield_reason = None;
            let status = VmStatus::Waiting(waiting.op_id);
            self.notify_debugger_status(&mut debugger, status);
            return Ok(status);
        }
        self.instance.last_yield_reason = None;
        if self.run_ctx.epoch_rearm_pending {
            self.rearm_epoch_after_yield_if_needed();
        }
        if debugger.is_none()
            && !self.interruption_enabled()
            && (!allow_jit
                || (!self.jit_config().enabled
                    && (!self.has_aot_program() || self.engine.aot_interpreter_boundary_hit)))
            && let Some(status) = self.run_fast_interpreter(allow_jit)?
        {
            return Ok(status);
        }

        loop {
            if self.run_ctx.epoch_rearm_pending {
                self.rearm_epoch_after_yield_if_needed();
            }
            if let Some(active_debugger) = debugger.as_deref_mut() {
                active_debugger.on_instruction(self);
            }

            if allow_jit
                && self.has_aot_program()
                && !self.engine.aot_interpreter_boundary_hit
                && !self.drop_contract_events_enabled()
            {
                let outcome = match self.execute_aot_entry() {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        if let Some(reason) = Self::yielded_interrupt_reason(&err) {
                            self.mark_interrupt_yield(reason);
                            if self.handle_debugger_error(&mut debugger, &err) {
                                continue;
                            }
                            let status = VmStatus::Yielded;
                            self.notify_debugger_status(&mut debugger, status);
                            return Ok(status);
                        }
                        if self.handle_debugger_error(&mut debugger, &err) {
                            continue;
                        }
                        return Err(err);
                    }
                };
                if let Some(status) = self.finish_outcome(&mut debugger, outcome) {
                    return Ok(status);
                }
                continue;
            }

            if self.engine.aot_interpreter_boundary_hit
                && debugger.is_none()
                && !self.interruption_enabled()
                && !self.jit_config().enabled
                && let Some(status) = self.run_fast_interpreter(false)?
            {
                return Ok(status);
            }

            if allow_jit
                && self.jit_config().enabled
                && self.host.builtin_overrides.is_empty()
                && !self.drop_contract_events_enabled()
                && !self.active_frame_has_shared_capture_cells()
            {
                let frame_key = self.active_frame_key();
                let trace_id = if self.engine.jit.callable_frame_is_blocked(frame_key) {
                    None
                } else {
                    let stack_depth = self.active_operand_stack_len();
                    let entry_local_types = (frame_key != crate::vm::native::ROOT_FRAME_KEY)
                        .then(|| self.active_local_types());
                    let entry_callable_prototypes = self.active_local_callable_prototypes();
                    let program = &self.program;
                    self.engine.jit.observe_hot_entry_with_local_types(
                        frame_key,
                        self.instance.ip,
                        stack_depth,
                        entry_local_types.as_deref(),
                        entry_callable_prototypes.as_deref(),
                        program,
                    )
                };
                if let Some(trace_id) = trace_id {
                    let outcome = match self.execute_jit_entry(trace_id) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            if let Some(reason) = Self::yielded_interrupt_reason(&err) {
                                self.mark_interrupt_yield(reason);
                                if self.handle_debugger_error(&mut debugger, &err) {
                                    continue;
                                }
                                let status = VmStatus::Yielded;
                                self.notify_debugger_status(&mut debugger, status);
                                return Ok(status);
                            }
                            if self.handle_debugger_error(&mut debugger, &err) {
                                continue;
                            }
                            return Err(err);
                        }
                    };
                    if let Some(status) = self.finish_outcome(&mut debugger, outcome) {
                        return Ok(status);
                    }
                    continue;
                }
            }

            if self.instance.ip >= self.program.code.len() {
                return Err(VmError::BytecodeBounds);
            }

            if self.interruption_enabled()
                && let Err(err) = self.charge_interrupt_tick()
            {
                if let Some(reason) = Self::yielded_interrupt_reason(&err) {
                    self.mark_interrupt_yield(reason);
                    if self.handle_debugger_error(&mut debugger, &err) {
                        continue;
                    }
                    let status = VmStatus::Yielded;
                    self.notify_debugger_status(&mut debugger, status);
                    return Ok(status);
                }
                if self.handle_debugger_error(&mut debugger, &err) {
                    continue;
                }
                return Err(err);
            }

            let opcode = self.read_u8()?;
            let allow_superinstructions = debugger.is_none() && !self.interruption_enabled();
            let outcome =
                match self.execute_interpreter_instruction(opcode, allow_superinstructions) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        if let Some(reason) = Self::yielded_interrupt_reason(&err) {
                            self.mark_interrupt_yield(reason);
                            if self.handle_debugger_error(&mut debugger, &err) {
                                continue;
                            }
                            let status = VmStatus::Yielded;
                            self.notify_debugger_status(&mut debugger, status);
                            return Ok(status);
                        }
                        if self.handle_debugger_error(&mut debugger, &err) {
                            continue;
                        }
                        return Err(err);
                    }
                };
            if let Some(status) = self.finish_outcome(&mut debugger, outcome) {
                return Ok(status);
            }
        }
    }

    #[inline(always)]
    pub(super) fn execute_interpreter_instruction(
        &mut self,
        opcode: u8,
        allow_superinstructions: bool,
    ) -> VmResult<ExecOutcome> {
        match opcode {
            x if x == OpCode::Nop as u8 => {}
            x if x == OpCode::Ret as u8 => {
                let ret_site = self.instance.ip - 1;
                return self.complete_active_frame(ret_site);
            }
            x if x == OpCode::Ldc as u8 => {
                let opcode_ip = self.instance.ip - 1;
                let value = if let Some(value) = self.decoded_ldc_value_at(opcode_ip).cloned() {
                    self.instance.ip += 4;
                    value
                } else {
                    let index = self.read_u32()?;
                    self.program
                        .constants
                        .get(index as usize)
                        .cloned()
                        .ok_or(VmError::InvalidConstant(index))?
                };
                self.instance.stack.push(value);
            }
            x if x == OpCode::Add as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_add_op()?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_add_op()?
                    }
                    STRING_STRING_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.string_concat_op()?
                    }
                    BYTES_BYTES_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.bytes_concat_op()?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.binary_add_op()?
                    }
                }
            }
            x if x == OpCode::Sub as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_binary_numeric_op(|lhs, rhs| Ok(lhs.wrapping_sub(rhs)))?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_binary_numeric_op(|lhs, rhs| Ok(lhs - rhs))?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.binary_numeric_op(
                            |lhs, rhs| Ok(lhs.wrapping_sub(rhs)),
                            |lhs, rhs| Ok(lhs - rhs),
                        )?
                    }
                }
            }
            x if x == OpCode::Mul as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_binary_numeric_op(|lhs, rhs| Ok(lhs.wrapping_mul(rhs)))?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_binary_numeric_op(|lhs, rhs| Ok(lhs * rhs))?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.binary_numeric_op(
                            |lhs, rhs| Ok(lhs.wrapping_mul(rhs)),
                            |lhs, rhs| Ok(lhs * rhs),
                        )?
                    }
                }
            }
            x if x == OpCode::Div as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_binary_numeric_op(checked_int_div)?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_binary_numeric_op(|lhs, rhs| Ok(lhs / rhs))?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.binary_numeric_op(checked_int_div, |lhs, rhs| Ok(lhs / rhs))?
                    }
                }
            }
            x if x == OpCode::Shl as u8 => {
                let rhs = self.pop_shift_amount()?;
                let lhs = self.pop_int()?;
                self.instance.stack.push(Value::Int(lhs.wrapping_shl(rhs)));
            }
            x if x == OpCode::Shr as u8 => {
                let rhs = self.pop_shift_amount()?;
                let lhs = self.pop_int()?;
                self.instance.stack.push(Value::Int(lhs.wrapping_shr(rhs)));
            }
            x if x == OpCode::Lshr as u8 => {
                let rhs = self.pop_shift_amount()?;
                let lhs = self.pop_int()?;
                self.instance
                    .stack
                    .push(Value::Int(logical_shr_i64(lhs, rhs)));
            }
            x if x == OpCode::Mod as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_binary_numeric_op(checked_int_rem)?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_binary_numeric_op(|lhs, rhs| Ok(lhs % rhs))?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.binary_numeric_op(checked_int_rem, |lhs, rhs| Ok(lhs % rhs))?
                    }
                }
            }
            x if x == OpCode::And as u8 => {
                let rhs = self.pop_bool()?;
                let lhs = self.pop_bool()?;
                self.instance.stack.push(Value::Bool(lhs && rhs));
            }
            x if x == OpCode::Or as u8 => {
                let rhs = self.pop_bool()?;
                let lhs = self.pop_bool()?;
                self.instance.stack.push(Value::Bool(lhs || rhs));
            }
            x if x == OpCode::Not as u8 => self.unary_not_op()?,
            x if x == OpCode::Neg as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_UNARY_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_neg_op()?
                    }
                    FLOAT_UNARY_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_neg_op()?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        match self.pop_numeric()? {
                            NumericValue::Int(value) => {
                                self.instance.stack.push(Value::Int(value.wrapping_neg()))
                            }
                            NumericValue::Float(value) => {
                                self.instance.stack.push(Value::Float(-value))
                            }
                        }
                    }
                }
            }
            x if x == OpCode::Ceq as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_eq_op()?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_eq_op()?
                    }
                    BOOL_BOOL_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.bool_eq_op()?
                    }
                    STRING_STRING_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.string_eq_op()?
                    }
                    NULL_NULL_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.null_eq_op()?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        let rhs = self.pop_value()?;
                        let lhs = self.pop_value()?;
                        self.instance.stack.push(Value::Bool(lhs == rhs));
                    }
                }
            }
            x if x == OpCode::Clt as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_compare_op(|lhs, rhs| lhs < rhs)?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_compare_op(|lhs, rhs| lhs < rhs)?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.compare_numeric_op(|lhs, rhs| lhs < rhs, |lhs, rhs| lhs < rhs)?
                    }
                }
            }
            x if x == OpCode::Cgt as u8 => {
                let ip = self.instance.ip - 1;
                match self.operand_type_hint(ip) {
                    INT_INT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.int_compare_op(|lhs, rhs| lhs > rhs)?
                    }
                    FLOAT_FLOAT_OPERAND_TYPE_HINT => {
                        self.record_operand_hint_hit();
                        self.float_compare_op(|lhs, rhs| lhs > rhs)?
                    }
                    _ => {
                        self.record_operand_hint_miss();
                        self.compare_numeric_op(|lhs, rhs| lhs > rhs, |lhs, rhs| lhs > rhs)?
                    }
                }
            }
            x if x == OpCode::Br as u8 => {
                let opcode_ip = self.instance.ip - 1;
                let target = if let Some(target) = self.decoded_jump_target_at(opcode_ip) {
                    self.instance.ip += 4;
                    target
                } else {
                    self.read_u32()? as usize
                };
                if self.decoded_jump_target_is_valid_at(opcode_ip) {
                    self.instance.ip = target;
                } else {
                    self.jump_to(target)?;
                }
            }
            x if x == OpCode::Brfalse as u8 => {
                let opcode_ip = self.instance.ip - 1;
                let target = if let Some(target) = self.decoded_jump_target_at(opcode_ip) {
                    self.instance.ip += 4;
                    target
                } else {
                    self.read_u32()? as usize
                };
                let condition = self.pop_bool()?;
                if !condition {
                    if self.decoded_jump_target_is_valid_at(opcode_ip) {
                        self.instance.ip = target;
                    } else {
                        self.jump_to(target)?;
                    }
                }
            }
            x if x == OpCode::Pop as u8 => {
                self.pop_value()?;
            }
            x if x == OpCode::Dup as u8 => {
                let value = self.peek_value()?.clone();
                self.instance.stack.push(value);
            }
            x if x == OpCode::Ldloc as u8 => {
                let opcode_ip = self.instance.ip - 1;
                let index = if let Some(index) = self.decoded_local_index_at(opcode_ip) {
                    self.instance.ip += 1;
                    index
                } else {
                    self.read_u8()?
                };
                if self.try_fuse_scalar_sequence(index, allow_superinstructions)? {
                    return Ok(ExecOutcome::Continue);
                }
                let value = self.load_local_value(index)?;
                self.instance.stack.push(value);
            }
            x if x == OpCode::Stloc as u8 => {
                let opcode_ip = self.instance.ip - 1;
                let index = if let Some(index) = self.decoded_local_index_at(opcode_ip) {
                    self.instance.ip += 1;
                    index
                } else {
                    self.read_u8()?
                };
                let value = self.pop_value()?;
                self.store_local_with_drop_contract(index, value)?;
            }
            x if x == OpCode::Call as u8 => {
                let call_ip = self.instance.ip - 1;
                let index = self.read_u16()?;
                let argc_u8 = self.read_u8()?;
                let can_fuse_tail_halt = self.can_fuse_call_ret_pattern();
                match self.execute_host_call(index, argc_u8, call_ip)? {
                    HostCallExecOutcome::Returned => {
                        if can_fuse_tail_halt {
                            if self.interruption_enabled() {
                                self.charge_interrupt_tick()?;
                            }
                            self.instance.ip = self.instance.ip.saturating_add(1);
                            let ret_site = self.instance.ip - 1;
                            return self.complete_active_frame(ret_site);
                        }
                    }
                    HostCallExecOutcome::Halted => return Ok(ExecOutcome::Halted),
                    HostCallExecOutcome::Yielded => {
                        self.instance.last_yield_reason = Some(VmYieldReason::Host);
                        return Ok(ExecOutcome::Yielded);
                    }
                    HostCallExecOutcome::Pending(op_id) => return Ok(ExecOutcome::Waiting(op_id)),
                }
            }

            x if x == OpCode::CallValue as u8 => {
                let call_ip = self.instance.ip.saturating_sub(1);
                let argc = self.read_u8()?;
                return self.execute_call_value(argc, Some(call_ip), true);
            }
            x if x == OpCode::CallScript as u8 => {
                let call_ip = self.instance.ip.saturating_sub(1);
                let prototype_id = self.read_u32()?;
                let argc = self.read_u8()?;
                return self.execute_call_script(prototype_id, argc, call_ip);
            }
            other => return Err(VmError::InvalidOpcode(other)),
        }
        Ok(ExecOutcome::Continue)
    }

    pub fn resume(&mut self) -> VmResult<VmStatus> {
        self.ensure_scope_ready()?;
        let allow_jit = !matches!(
            self.instance
                .execution_frames
                .last()
                .map(|frame| &frame.continuation),
            Some(FrameContinuation::ReturnToHost)
        );
        let status = match self.run_internal(None, allow_jit) {
            Ok(status) => status,
            Err(error) => {
                let cleanup = self.abort_callable_stream_on_run_error();
                return Err(preserve_stream_cleanup(error, cleanup));
            }
        };
        self.resume_callable_stream_after_run(status)
    }

    pub fn stack(&self) -> &[Value] {
        &self.instance.stack
    }

    pub fn locals(&self) -> &[Value] {
        &self.instance.locals
    }

    pub fn set_local(&mut self, index: u8, value: Value) -> VmResult<()> {
        self.absolute_local_index(index)?;
        self.revoke_capture_certification();
        self.store_local_with_drop_contract(index, value)?;
        let config = *self.engine.jit.config();
        self.set_jit_config(config);
        Ok(())
    }

    pub fn program(&self) -> &Program {
        self.program.as_ref()
    }

    /// Returns the bound host function count.
    pub fn bound_function_count(&self) -> usize {
        self.host.host_functions.len()
    }

    /// Mutable access to the VM's isolated execution scope.
    ///
    /// The scope owns one resource registry and one operation registry; this
    /// is the host-facing surface for allocating/borrowing resources and
    /// starting/cancelling operations without reaching into VM private state.
    pub fn execution_scope(&mut self) -> &mut crate::vm::execution_scope::ExecutionScope {
        &mut self.host.execution_scope
    }

    /// Returns the generic host boundary for this VM.
    ///
    /// [`HostContext`] exposes typed
    /// per-VM module state and the generic host-agnostic execution-scope SDK
    /// to external host extensions without leaking the underlying host runtime
    /// or naming a builtin domain module.
    pub fn host_context(&mut self) -> crate::vm::host_context::HostContext<'_> {
        crate::vm::host_context::HostContext::new(self)
    }

    /// Borrows already-initialized per-VM host state of `T`, if any.
    ///
    /// This is the host-agnostic read seam for diagnostics that only have a
    /// shared VM borrow (host modules expose their own configuration /
    /// statistics helpers on top of it). It never initializes the state:
    /// resolution and lazy initialization go through
    /// [`HostContext::ensure_host_state`](crate::vm::host_context::HostContext::ensure_host_state).
    pub fn host_state<T: crate::host_api::HostState>(
        &self,
    ) -> Option<crate::vm::host_state::HostStateRef<'_, T>> {
        self.host.host_state::<T>()
    }

    /// Installs a host-private state requirement list, returning the
    /// deduplicated requirements.
    ///
    /// Identical providers deduplicate; a conflicting requirement (a second
    /// concrete type claiming one state key) fails before any mutation.
    pub fn install_host_state_requirements(
        &mut self,
        requirements: &[crate::host_api::HostStateRequirement],
    ) -> Result<Vec<crate::host_api::HostStateRequirement>, crate::vm::host_state::HostStateError>
    {
        self.host.install_host_state_requirements(requirements)
    }

    /// Installs a [`HostExtension`]
    /// onto this VM.
    ///
    /// Registration (into the VM's bound host-function registry) is
    /// transactional and runs before the install phase, so a fallible
    /// registration/registry-binding failure surfaces before any per-VM
    /// module state is installed.
    pub fn install_extension(
        &mut self,
        extension: &dyn crate::vm::host_extension::HostExtension,
    ) -> VmResult<()> {
        extension.install_into(self)
    }

    pub fn has_bound_function(&self, name: &str) -> bool {
        self.host.host_function_symbols.contains_key(name)
    }

    pub fn ip(&self) -> usize {
        self.instance.ip
    }

    pub(super) fn owns_callable(&self, value: &Value) -> bool {
        let Value::Callable(target) = value else {
            return false;
        };
        self.instance.owned_callables.iter().any(|owned| {
            owned
                .upgrade()
                .is_some_and(|owned| Arc::ptr_eq(&owned, target))
        })
    }

    pub fn resolve_exported_callable(&self, name: &str) -> VmResult<Value> {
        let exported = self
            .program
            .exported_callables
            .iter()
            .find(|exported| exported.name == name)
            .ok_or_else(|| {
                VmError::HostError(format!("unknown exported script function '{name}'"))
            })?;
        let value = self
            .instance
            .locals
            .get(exported.local_slot as usize)
            .cloned()
            .ok_or(VmError::InvalidLocal(
                u8::try_from(exported.local_slot).unwrap_or(u8::MAX),
            ))?;
        if matches!(value, Value::Callable(_)) {
            Ok(value)
        } else {
            Err(VmError::InvalidFrameState(
                "exported script function is not initialized",
            ))
        }
    }

    pub fn debug_info(&self) -> Option<&crate::debug_info::DebugInfo> {
        self.program.debug.as_ref()
    }

    pub fn call_depth(&self) -> usize {
        self.instance.call_depth
    }

    pub fn queue_callable(&mut self, callable: Value, args: Vec<Value>) -> VmResult<()> {
        self.queue_callable_with_subscription(callable, args, None)
    }

    pub(super) fn queue_callable_with_subscription(
        &mut self,
        callable: Value,
        args: Vec<Value>,
        subscription: Option<Arc<AtomicBool>>,
    ) -> VmResult<()> {
        if self.instance.shutdown {
            return Err(VmError::InvalidFrameState("vm is shut down"));
        }
        if !matches!(&callable, Value::Callable(_)) {
            return Err(VmError::InvalidCallable);
        }
        if !self.owns_callable(&callable) {
            return Err(VmError::InvalidFrameState(
                "callable does not belong to this vm",
            ));
        }
        self.instance.queued_callables.push_back(QueuedCallable {
            callable,
            args,
            subscription,
        });
        Ok(())
    }

    pub fn queued_callable_count(&self) -> usize {
        self.instance.queued_callables.len()
    }

    pub fn drain_callable_queue(&mut self) -> VmResult<Vec<Value>> {
        self.ensure_callback_publication_resolved()?;
        if self.instance.draining_queued_callables {
            return Err(VmError::InvalidFrameState(
                "callable queue is already being drained",
            ));
        }
        if !self.instance.execution_frames.is_empty() {
            return Err(VmError::InvalidFrameState(
                "queued callables can only run after the root frame halts",
            ));
        }
        self.instance.draining_queued_callables = true;
        let mut results = Vec::with_capacity(self.instance.queued_callables.len());
        while let Some(queued) = self.instance.queued_callables.pop_front() {
            if queued
                .subscription
                .as_ref()
                .is_some_and(|active| !active.load(Ordering::Acquire))
            {
                continue;
            }
            match self.start_callable(queued.callable, &queued.args) {
                Ok(VmStatus::Halted) => {
                    let Some(result) = self.instance.host_return.take() else {
                        self.instance.completed_callable_results.extend(results);
                        self.instance.draining_queued_callables = false;
                        return Err(VmError::InvalidFrameState(
                            "queued invocation completed without a result",
                        ));
                    };
                    results.push(result);
                }
                Ok(VmStatus::Yielded) => {
                    self.instance.completed_callable_results.extend(results);
                    self.instance.draining_queued_callables = false;
                    return Err(VmError::InvalidFrameState(
                        "queued invocation yielded; resume it before draining again",
                    ));
                }
                Ok(VmStatus::Waiting(_)) => {
                    self.instance.completed_callable_results.extend(results);
                    self.instance.draining_queued_callables = false;
                    return Err(VmError::InvalidFrameState(
                        "queued invocation is waiting; resume it before draining again",
                    ));
                }
                Err(err) => {
                    self.instance.completed_callable_results.extend(results);
                    self.instance.draining_queued_callables = false;
                    return Err(err);
                }
            }
        }
        self.instance.draining_queued_callables = false;
        Ok(results)
    }

    pub fn shutdown(&mut self) {
        // Shutdown has no error return; leave the active stream intact until
        // its completion hook returns and the caller can shut down externally.
        if self.stream_completion_running() {
            return;
        }
        self.revoke_capture_certification();
        self.invalidate_callback_registries();
        let _ = self.cancel_waiting_host_op_with_reason(
            crate::vm::operation::OperationCancelReason::VmDrop,
        );
        let _ = self.cancel_callable_stream_with_reason(
            crate::vm::operation::OperationCancelReason::VmDrop,
        );
        let _ = self.terminate_all_callable_streams_with_reason(
            crate::vm::operation::OperationCancelReason::VmDrop,
        );
        self.host
            .cancel_submitted_host_ops(crate::vm::operation::OperationCancelReason::VmDrop);
        // Begin execution-scope shutdown (first-reason-wins; sealing the
        // operation registry) before tearing down interpreter state.
        let _ = self
            .host
            .execution_scope
            .begin_close(crate::vm::resource::ResourceCloseReason::VmDrop);
        self.host.scoped_operation_completions.clear();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let _ = self.host.execution_scope.poll_close(&mut cx);
        self.instance.queued_callables.clear();
        self.instance.completed_callable_results.clear();
        self.instance.owned_callables.clear();
        callable_maintenance::identities_cleared(&mut self.host.module_state_store);
        self.instance.draining_queued_callables = false;
        self.clear_stack_with_drop_contract();
        self.instance.capture_cells.clear();
        self.instance.shared_capture_slots.clear();
        self.clear_locals_with_drop_contract();
        self.instance.execution_frames.clear();
        self.instance.active_local_base_cache = 0;
        self.instance.active_operand_stack_base_cache = 0;
        self.instance.call_depth = 0;
        self.instance.host_return = None;
        self.instance.waiting_host_op = None;
        self.instance.drop_invocation_state();
        // A shutdown VM owns no dispatch and no suspended fragment level, so a
        // later `is_reusable`/reset check cannot inherit a leaked counter.
        self.instance.host_dispatch_depth = 0;
        self.instance.host_borrow_depth = 0;
        self.instance.fragment_call_depth = 0;
        self.instance.shutdown = true;
    }

    pub(super) fn register_callback_registry(&mut self, active: &Arc<AtomicBool>) {
        self.instance.register_callback_registry(active);
    }

    fn invalidate_callback_registries(&mut self) {
        self.instance.invalidate_callback_registries();
    }

    pub fn start_callable(&mut self, callable: Value, args: &[Value]) -> VmResult<VmStatus> {
        self.ensure_scope_ready()?;
        if self.instance.shutdown {
            return Err(VmError::InvalidFrameState("vm is shut down"));
        }
        if !matches!(&callable, Value::Callable(_)) {
            return Err(VmError::InvalidCallable);
        }
        if !self.owns_callable(&callable) {
            return Err(VmError::InvalidFrameState(
                "callable does not belong to this vm",
            ));
        }
        if !self.instance.execution_frames.is_empty() {
            return Err(VmError::InvalidFrameState(
                "host invocation requires a halted VM",
            ));
        }
        let argc = u8::try_from(args.len())
            .map_err(|_| VmError::InvalidFrameState("too many arguments"))?;
        let stack_base = self.instance.stack.len();
        let frame_count = self.instance.execution_frames.len();
        self.instance.stack.push(callable);
        self.instance.stack.extend_from_slice(args);
        self.instance.host_return = None;
        let outcome = match self.execute_call_value(argc, None, true) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.abort_host_invocation(stack_base, frame_count);
                return Err(error);
            }
        };
        if self.instance.execution_frames.len() == frame_count {
            let result = match outcome {
                ExecOutcome::Continue | ExecOutcome::Halted => {
                    self.instance.stack.pop().unwrap_or(Value::Null)
                }
                ExecOutcome::Yielded => {
                    self.abort_host_invocation(stack_base, frame_count);
                    return Err(VmError::InvalidFrameState(
                        "direct host callable invocation yielded",
                    ));
                }
                ExecOutcome::Waiting(_) => {
                    self.abort_host_invocation(stack_base, frame_count);
                    return Err(VmError::InvalidFrameState(
                        "direct host callable invocation is waiting",
                    ));
                }
            };
            self.instance.stack.truncate(stack_base);
            self.instance.host_return = Some(result);
            return Ok(VmStatus::Halted);
        }
        if let Some(frame) = self.instance.execution_frames.last_mut() {
            frame.continuation = FrameContinuation::ReturnToHost;
        }
        // Host-root frames use the same typed return continuation and native
        // frame ABI as guest calls. Preserve configured backend execution here;
        // disabling it silently made standalone callbacks interpreter-only.
        match self.run_internal(None, true) {
            Ok(status) => Ok(status),
            Err(error) => {
                self.abort_host_invocation(stack_base, frame_count);
                Err(error)
            }
        }
    }

    pub fn invoke_callable(&mut self, callable: Value, args: &[Value]) -> VmResult<Value> {
        let stack_base = self.instance.stack.len();
        let frame_count = self.instance.execution_frames.len();
        match self.start_callable(callable, args)? {
            VmStatus::Halted => self
                .instance
                .host_return
                .take()
                .ok_or(VmError::InvalidFrameState(
                    "host invocation completed without a result",
                )),
            VmStatus::Yielded => {
                self.abort_host_invocation(stack_base, frame_count);
                Err(VmError::InvalidFrameState("host invocation yielded"))
            }
            VmStatus::Waiting(_) => {
                self.abort_host_invocation(stack_base, frame_count);
                Err(VmError::InvalidFrameState("host invocation is waiting"))
            }
        }
    }

    fn abort_host_invocation(&mut self, stack_base: usize, frame_count: usize) {
        while self.instance.execution_frames.len() > frame_count {
            let Some(frame) = self.instance.execution_frames.pop() else {
                break;
            };
            self.release_capture_frame(frame.local_base);
            let frame_end = match frame.local_base.checked_add(frame.local_count) {
                Some(end) => end,
                None => self.instance.locals.len(),
            };
            self.instance
                .capture_cells
                .retain(|absolute, _| *absolute < frame.local_base || *absolute >= frame_end);
            self.instance
                .shared_capture_slots
                .retain(|absolute| *absolute < frame.local_base || *absolute >= frame_end);
            if frame.local_base <= self.instance.locals.len() {
                let drained = self
                    .instance
                    .locals
                    .drain(frame.local_base..)
                    .collect::<Vec<_>>();
                for value in drained {
                    self.drop_value_with_contract(value);
                }
            }
        }
        self.instance.active_local_base_cache = self
            .instance
            .execution_frames
            .last()
            .map(|frame| frame.local_base)
            .unwrap_or(0);
        self.instance.active_operand_stack_base_cache = self
            .instance
            .execution_frames
            .last()
            .map(|frame| frame.operand_stack_base)
            .unwrap_or(0);
        while self.instance.stack.len() > stack_base {
            if let Some(value) = self.instance.stack.pop() {
                self.drop_value_with_contract(value);
            }
        }
        self.sync_call_depth();
        self.instance.host_return = None;
        let _ = self.cancel_waiting_host_op();
        self.instance.last_yield_reason = None;
        self.instance
            .map_iterators
            .truncate(self.instance.call_depth.saturating_add(1));
    }

    /// Restores the suspended outer-run state after a fragment invocation or
    /// its unwind. `abort_host_invocation` does not restore `ip`, so this must
    /// run on every path that entered a frame.
    fn restore_fragment_baseline(&mut self, saved: &mut FragmentCallBaseline) {
        self.instance.ip = saved.ip;
        self.instance.stack.truncate(saved.stack_len);
        self.instance.host_return = saved.host_return.clone();
        self.instance.last_yield_reason = saved.yield_reason;
        self.instance.call_depth = saved.call_depth;
        self.instance.active_local_base_cache = saved.active_local_base;
        self.instance.active_operand_stack_base_cache = saved.active_operand_stack_base;
        // The nested run may have grown, trimmed or overwritten iterator frames
        // above the snapshot base (including the host dispatch frame that was
        // in flight). Reinstall the exact slots, not just the old length: the
        // in-flight host iterator keeps its position and its current key/value.
        self.instance
            .map_iterators
            .truncate(saved.map_iterator_base);
        self.instance
            .map_iterators
            .append(&mut saved.map_iterator_frames);
    }

    /// The interpreter-only nested driver for a same-VM fragment invocation.
    ///
    /// This deliberately is not `run_internal`: that is a run *boundary* (it
    /// closes map iterators on error and converts fuel/epoch exhaustion into
    /// `Ok(Yielded)`). A nested entry must keep those errors as errors, so the
    /// loop below mirrors the interpreter arm and propagates `OutOfFuel` /
    /// `EpochDeadlineReached` with their original payload.
    fn run_fragment_nested(&mut self) -> VmResult<VmStatus> {
        self.ensure_call_bindings()?;
        self.instance.last_yield_reason = None;
        if self.run_ctx.epoch_rearm_pending {
            self.rearm_epoch_after_yield_if_needed();
        }
        loop {
            if self.instance.ip >= self.program.code.len() {
                return Err(VmError::BytecodeBounds);
            }
            if self.interruption_enabled() {
                // Fuel/epoch ticks stay hard errors here: the enclosing run
                // observes the reason instead of a collapse to InvalidFrameState.
                self.charge_interrupt_tick()?;
            }
            let opcode = self.read_u8()?;
            let allow_superinstructions = !self.interruption_enabled();
            let outcome = self.execute_interpreter_instruction(opcode, allow_superinstructions)?;
            match outcome {
                ExecOutcome::Continue => {}
                ExecOutcome::Halted => {
                    self.instance.last_yield_reason = None;
                    return Ok(VmStatus::Halted);
                }
                ExecOutcome::Yielded => {
                    if self.instance.last_yield_reason.is_none() {
                        self.instance.last_yield_reason = Some(VmYieldReason::Host);
                    }
                    return Ok(VmStatus::Yielded);
                }
                ExecOutcome::Waiting(op_id) => {
                    self.instance.last_yield_reason = None;
                    return Ok(VmStatus::Waiting(op_id));
                }
            }
        }
    }

    /// Per-VM append budget.
    pub fn fragment_budget(&self) -> FragmentBudget {
        self.fragment_budget
    }

    /// Replaces the per-VM append budget.
    pub fn set_fragment_budget(&mut self, budget: FragmentBudget) {
        self.fragment_budget = budget;
    }

    /// Maximum nesting of fragment-entry invocations from host dispatch.
    pub fn max_fragment_call_depth(&self) -> usize {
        self.max_fragment_call_depth
    }

    /// Sets the bound on nested fragment-entry invocations.
    ///
    /// The limit must be greater than zero. The current nesting depth is not
    /// unwound; the new limit is checked before the next entry is invoked.
    pub fn set_max_fragment_call_depth(&mut self, limit: usize) -> VmResult<()> {
        if limit == 0 {
            return Err(VmError::InvalidCallStackLimit(limit));
        }
        self.max_fragment_call_depth = limit;
        Ok(())
    }

    /// Compiles `source` with the caller's flavor/options and appends it to
    /// this VM's program. The fragment becomes a zero-arity entry callable.
    pub fn append_source_fragment(
        &mut self,
        source: &str,
        flavor: crate::compiler::SourceFlavor,
        options: &crate::compiler::CompileSourceFileOptions,
        label: Option<&str>,
    ) -> Result<FragmentEntry, FragmentError> {
        let compiled =
            crate::compile_source_with_flavor_and_options(source, flavor, options.clone())?;
        self.append_compiled_fragment(compiled, label)
    }

    /// Same, through the capture-certified compiler so the merge can extend
    /// the VM's existing capture certification.
    pub fn append_source_fragment_certified(
        &mut self,
        source: &str,
        flavor: crate::compiler::SourceFlavor,
        options: &crate::compiler::CompileSourceFileOptions,
        label: Option<&str>,
    ) -> Result<FragmentEntry, FragmentError> {
        let certified = crate::compile_source_with_flavor_and_options_with_capture_certification(
            source,
            flavor,
            options.clone(),
        )?;
        self.append_certified_compilation(certified, label)
    }

    /// Appends an already-compiled (uncertified) fragment. Callers that want
    /// to reuse one fragment across VMs must keep their own `CompiledProgram`
    /// and pass a fresh compile.
    pub fn append_compiled_fragment(
        &mut self,
        compiled: crate::compiler::CompiledProgram,
        label: Option<&str>,
    ) -> Result<FragmentEntry, FragmentError> {
        let fragment_locals = compiled.locals;
        let fragment_program = compiled.program;
        let appended = self.program.append_fragment(
            fragment_program,
            fragment_locals,
            label,
            &self.fragment_budget,
        )?;
        let entry = appended.entry.clone();
        self.install_appended_program_certified(appended, None)?;
        Ok(entry)
    }

    pub(crate) fn append_certified_compilation(
        &mut self,
        certified: crate::compiler::CertifiedCompilation,
        label: Option<&str>,
    ) -> Result<FragmentEntry, FragmentError> {
        let (compiled, facts) = certified.into_parts();
        let fragment_locals = compiled.locals;
        let fragment_program = compiled.program;
        let appended = self.program.append_fragment(
            fragment_program,
            fragment_locals,
            label,
            &self.fragment_budget,
        )?;
        let entry = appended.entry.clone();
        self.install_appended_program_certified(appended, Some(facts))?;
        Ok(entry)
    }

    /// Installs the merged program produced by [`Program::append_fragment`].
    ///
    /// Append-only numbering means no live frame, local slot or owned callable
    /// changes meaning, so install is legal while a host call is dispatching:
    /// the caller's `ip`, frame list, local slots, owned callables and
    /// in-flight host slot table all keep their identities, and only the
    /// program-derived backend caches are rebound. It never resets the
    /// instance or invalidates callback registries. Neither a stack-borrowed
    /// dispatch nor a stack-detached one is refused here: install touches no
    /// interpreter stack state, so only *entry* is gated on the dispatch kind.
    /// Native/JIT dispatch is the one state that cannot install, because
    /// compiled code embeds offsets and constant addresses from the old
    /// program. Returns the new entry record.
    pub fn install_appended_program(
        &mut self,
        appended: AppendedProgram,
    ) -> Result<FragmentEntry, FragmentError> {
        let entry = appended.entry.clone();
        self.install_appended_program_certified(appended, None)?;
        Ok(entry)
    }

    pub(crate) fn install_appended_program_certified(
        &mut self,
        appended: AppendedProgram,
        facts: Option<crate::compiler::capture_certification::CaptureCertification>,
    ) -> VmResult<()> {
        let AppendedProgram { program, entry } = appended;
        validate_frame_allocation_limits(&program)?;
        if self.instance.shutdown {
            return Err(VmError::InvalidFrameState("vm is shut down"));
        }
        if self.stream_completion_running() {
            return Err(VmError::InvalidFrameState(
                "callable stream completion is running",
            ));
        }
        if self.instance.waiting_host_op.is_some() || self.instance.host_stream.is_some() {
            return Err(VmError::InvalidFrameState(
                "fragment install requires a non-waiting VM",
            ));
        }
        if self.engine.native_entry_depth > 0 {
            return Err(VmError::InvalidFrameState(
                "fragment install inside native execution",
            ));
        }

        let delta_proto = entry.prototypes.start as usize;
        let delta_code = entry.code.start as usize;
        let merged = Arc::new(program);
        let old = std::mem::replace(&mut self.program, merged);
        self.engine.rebind_program(&self.program);
        // Appended import slots must resolve before the next host call.
        self.host.resolved_calls_dirty = true;

        if self.has_capture_certification_state() {
            match facts {
                Some(facts) => {
                    self.extend_capture_certification(delta_proto, delta_code, facts);
                }
                None => {
                    // A partly unknown program must not stay trusted.
                    self.revoke_capture_certification();
                }
            }
        }
        drop(old);
        Ok(())
    }

    /// Creates the owned callable value for an appended entry.
    pub fn fragment_callable(&mut self, prototype_id: u32) -> VmResult<Value> {
        let entry = self
            .program
            .fragment_entry(prototype_id)
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        let kind = self
            .program
            .callable_prototypes
            .get(entry.prototype_id as usize)
            .map(|prototype| prototype.kind)
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        let callable = Arc::new(CallableValue {
            prototype_id,
            kind,
            env: None,
        });
        callable_maintenance::register(
            &mut self.instance.owned_callables,
            &mut self.host.module_state_store,
            Arc::downgrade(&callable),
        );
        Ok(Value::Callable(callable))
    }

    /// Runs an appended entry on this same VM, re-entrantly from a host call.
    ///
    /// Two admission states are legal, and nothing else:
    ///
    /// * **Halted** — no frames (a completed run popped its root) or exactly
    ///   the pristine root `Halt` frame (never started / reset). This is the
    ///   state `start_callable` accepts.
    /// * **Stack-detached host dispatch** — a host function whose call
    ///   operands were moved off the operand stack (`Dynamic`/`Static` and
    ///   owned dispatch) is executing (`instance.host_dispatch_depth > 0`), so
    ///   the live frames, the operand-stack tail and the instruction pointer
    ///   describe a *suspended call site* rather than an arbitrary interpreter
    ///   state. That is the boundary `eval`/`Function`/`load` need: the host
    ///   function appends a fragment and runs it while the enclosing script
    ///   waits inside its own `Call`.
    ///
    /// Any other live-frame state is rejected with a typed [`VmError`]: a
    /// pending host operation, a callable stream completion, native/JIT
    /// dispatch, a foreign frame stack outside a dispatch boundary, or a host
    /// body that is still borrowing the operand stack (`host_borrow_depth > 0`
    /// — builtin raw-stack composition and `StackDynamic`/`StackStatic`
    /// dispatch). In the last case a nested run would push into the vector the
    /// host's argument slice points at, so the entry is refused rather than
    /// allowed to alias it.
    ///
    /// The suspended outer state is saved and restored
    /// ([`FragmentCallBaseline`]), the fragment frame is a `ReturnToHost` frame
    /// (no new frame kind), and the private nested driver keeps `OutOfFuel` /
    /// `EpochDeadlineReached` exact instead of collapsing them into `Yielded`.
    /// The nested run's `call_depth` sits one index above the host dispatch's
    /// own iterator frame, and the frames the nested run could touch are moved
    /// into the baseline and reinstalled exactly on every exit path, so an
    /// in-flight host map iterator is neither overwritten nor dropped.
    /// Nesting is bounded by [`Vm::max_fragment_call_depth`] independently of
    /// fuel; fuel, epoch and the per-frame local budget are the VM's own
    /// shared limits, and program growth is bounded by the append budget.
    pub fn call_fragment_entry(&mut self, prototype_id: u32, args: &[Value]) -> VmResult<Value> {
        self.admit_fragment_entry(prototype_id, args)?;
        // One suspended level per entry. The counter is bounded without
        // consulting the shared fuel meter, so a fragment -> host -> fragment
        // cycle fails closed even when interruption metering is disabled.
        let depth = self.instance.fragment_call_depth;
        self.instance.fragment_call_depth = depth + 1;
        let result = self.run_admitted_fragment_entry(prototype_id);
        self.instance.fragment_call_depth = depth;
        result
    }

    /// Admission checks for [`Vm::call_fragment_entry`]: every check that can
    /// reject the call, with no mutation.
    fn admit_fragment_entry(&mut self, prototype_id: u32, args: &[Value]) -> VmResult<()> {
        // Checked before anything that could touch the operand stack: a host
        // body holding a live borrow of it (builtin raw-stack composition,
        // `StackDynamic`/`StackStatic` dispatch) must be refused up front, so
        // no nested VM work can push into the vector its argument slice points
        // at.
        if self.instance.host_borrow_depth > 0 {
            return Err(VmError::InvalidFrameState(
                "fragment call inside stack-borrowed host dispatch",
            ));
        }
        self.ensure_scope_ready()?;
        if self.instance.shutdown {
            return Err(VmError::InvalidFrameState("vm is shut down"));
        }
        self.program
            .fragment_entry(prototype_id)
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        if !args.is_empty() {
            return Err(VmError::CallableArityMismatch {
                prototype_id,
                expected: 0,
                got: args.len().min(u8::MAX as usize) as u8,
            });
        }
        if self.instance.waiting_host_op.is_some() || self.instance.host_stream.is_some() {
            return Err(VmError::InvalidFrameState(
                "fragment call requires a non-waiting VM",
            ));
        }
        if self.stream_completion_running() {
            return Err(VmError::InvalidFrameState(
                "fragment call inside callable stream completion",
            ));
        }
        if self.engine.native_entry_depth > 0 {
            return Err(VmError::InvalidFrameState(
                "fragment call inside native execution",
            ));
        }
        if self.instance.host_dispatch_depth == 0 {
            // Outside a dispatch boundary only a halted VM is admissible: no
            // frames at all, or exactly the pristine root `Halt` frame. Every
            // other frame shape is a live interpreter state the save/restore
            // table cannot cover.
            match self.instance.execution_frames.as_slice() {
                [] => {}
                [frame]
                    if frame.prototype_id.is_none()
                        && frame.local_base == 0
                        && frame.operand_stack_base == 0
                        && frame.local_count == self.program.local_count => {}
                _ => {
                    return Err(VmError::InvalidFrameState(
                        "fragment call requires a halted VM or host dispatch",
                    ));
                }
            }
        }
        if self.instance.call_depth >= self.instance.max_script_call_depth {
            return Err(VmError::CallStackOverflow {
                limit: self.instance.max_script_call_depth,
            });
        }
        if self.instance.fragment_call_depth >= self.max_fragment_call_depth {
            return Err(VmError::CallStackOverflow {
                limit: self.max_fragment_call_depth,
            });
        }
        Ok(())
    }

    /// The save/nested-run/restore half of a fragment entry whose admission
    /// checks already passed.
    fn run_admitted_fragment_entry(&mut self, prototype_id: u32) -> VmResult<Value> {
        // Iterator frames at and above this index belong to the suspended host
        // dispatch (its body bumped `call_depth` by one for its own frame) and
        // are moved out while the nested run is live, so the fragment can
        // neither overwrite nor drop the in-flight host iterator.
        let map_iterator_base = self
            .instance
            .call_depth
            .min(self.instance.map_iterators.len());
        let mut saved = FragmentCallBaseline {
            ip: self.instance.ip,
            stack_len: self.instance.stack.len(),
            frame_len: self.instance.execution_frames.len(),
            host_return: self.instance.host_return.clone(),
            yield_reason: self.instance.last_yield_reason,
            call_depth: self.instance.call_depth,
            active_local_base: self.instance.active_local_base_cache,
            active_operand_stack_base: self.instance.active_operand_stack_base_cache,
            map_iterator_base,
            map_iterator_frames: self.instance.map_iterators.split_off(map_iterator_base),
        };
        let stack_base = saved.stack_len;
        let frame_base = saved.frame_len;

        let callable = match self.fragment_callable(prototype_id) {
            Ok(callable) => callable,
            Err(error) => {
                self.restore_fragment_baseline(&mut saved);
                return Err(error);
            }
        };
        self.instance.stack.push(callable);
        self.instance.host_return = None;
        // The entry frame is global-scope: it must not inherit caller locals.
        let outcome = match self.execute_call_value(0, None, false) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.abort_host_invocation(stack_base, frame_base);
                self.restore_fragment_baseline(&mut saved);
                return Err(error);
            }
        };
        if !matches!(outcome, ExecOutcome::Continue) {
            self.abort_host_invocation(stack_base, frame_base);
            self.restore_fragment_baseline(&mut saved);
            return Err(VmError::InvalidFrameState(
                "re-entrant fragment did not enter its frame",
            ));
        }
        if let Some(frame) = self.instance.execution_frames.last_mut() {
            frame.continuation = FrameContinuation::ReturnToHost;
        }

        let run_result = self.run_fragment_nested();
        let frames_at_baseline = self.instance.execution_frames.len() == frame_base;
        match run_result {
            Ok(VmStatus::Halted) if frames_at_baseline => {
                let value = self.instance.host_return.take().unwrap_or(Value::Null);
                self.instance.stack.truncate(stack_base);
                self.restore_fragment_baseline(&mut saved);
                Ok(value)
            }
            Ok(_) => {
                // `Yielded`/`Waiting` inside the fragment cannot be resumed:
                // the outer instruction pointer already points past the host
                // call's operands, so a re-execution would duplicate effects.
                self.abort_host_invocation(stack_base, frame_base);
                self.restore_fragment_baseline(&mut saved);
                Err(VmError::InvalidFrameState(
                    "re-entrant fragment did not complete",
                ))
            }
            Err(error) => {
                // Fuel/epoch exhaustion keeps its original payload; the outer
                // state is restored so the host contract still holds.
                self.abort_host_invocation(stack_base, frame_base);
                self.restore_fragment_baseline(&mut saved);
                Err(error)
            }
        }
    }

    pub(crate) fn take_invocation_result(&mut self) -> Option<Value> {
        self.instance.host_return.take()
    }
    /// Takes the next result from the callback completion queue. If no queued
    /// callback result exists, this also retains the legacy fallback to the
    /// current host return slot. Unresolved callback ownership retains both
    /// queues until explicit scope cleanup; no result can be taken then.
    pub fn take_callable_result(&mut self) -> Option<Value> {
        if self.instance.callback_publication_unresolved {
            return None;
        }
        self.instance
            .completed_callable_results
            .pop_front()
            .or_else(|| self.instance.host_return.take())
    }

    pub fn execution_frames(&self) -> Vec<VmExecutionFrameSnapshot> {
        self.instance
            .execution_frames
            .iter()
            .map(|frame| VmExecutionFrameSnapshot {
                continuation: match frame.continuation {
                    FrameContinuation::Halt => VmFrameContinuation::Halt,
                    FrameContinuation::ResumeBytecode { return_ip } => {
                        VmFrameContinuation::ResumeBytecode { return_ip }
                    }
                    FrameContinuation::ReturnToHost => VmFrameContinuation::ReturnToHost,
                },
                operand_stack_base: frame.operand_stack_base,
                local_base: frame.local_base,
                local_count: frame.local_count,
                prototype_id: frame.prototype_id,
            })
            .collect()
    }
}

fn ret_cleanup_site_is_boundary(code: &[u8], ret_site: usize) -> bool {
    let mut ip = 0usize;
    while ip < code.len() {
        let Ok(opcode) = crate::OpCode::try_from(code[ip]) else {
            return false;
        };
        if ip == ret_site {
            return opcode == crate::OpCode::Ret;
        }
        let Some(next) = ip
            .checked_add(1)
            .and_then(|value| value.checked_add(opcode.operand_len()))
        else {
            return false;
        };
        if next > code.len() {
            return false;
        }
        ip = next;
    }
    false
}

const RET_CLEANUP_MAX_HANDLES: usize = resource::handle::DEFAULT_MAX_RESOURCES;

fn collect_ret_resource_handles<'a>(
    value: &Value,
    schema: &crate::compiler::TypeSchema,
    lookup: NamedStructLookup<'a>,
    nodes: &'a mut usize,
    out: &'a mut Vec<(u64, crate::ResourceTypeKey)>,
) -> VmResult<()> {
    let mut walk = RetCleanupWalk {
        lookup,
        nodes,
        seen_containers: HashSet::new(),
        seen_handles: HashSet::new(),
        active_named: HashSet::new(),
        out,
    };
    walk.collect(value, schema, 0)
}

struct RetCleanupWalk<'a> {
    lookup: NamedStructLookup<'a>,
    nodes: &'a mut usize,
    seen_containers: HashSet<(usize, crate::compiler::TypeSchema)>,
    seen_handles: HashSet<u64>,
    active_named: HashSet<String>,
    out: &'a mut Vec<(u64, crate::ResourceTypeKey)>,
}

impl RetCleanupWalk<'_> {
    fn collect(
        &mut self,
        value: &Value,
        schema: &crate::compiler::TypeSchema,
        depth: usize,
    ) -> VmResult<()> {
        if !self.schema_owns(schema, depth)? {
            return Ok(());
        }
        self.walk(value, schema, depth)
    }

    fn charge(&mut self, depth: usize) -> VmResult<()> {
        if depth >= crate::host_api::MAX_HOST_SCHEMA_DEPTH {
            return Err(VmError::InvalidFrameState(
                "cleanup walk exceeded schema depth",
            ));
        }
        *self.nodes = self.nodes.checked_add(1).ok_or(VmError::InvalidFrameState(
            "cleanup walk node budget overflow",
        ))?;
        if *self.nodes > crate::host_api::MAX_HOST_SCHEMA_NODES {
            return Err(VmError::InvalidFrameState(
                "cleanup walk exceeded node budget",
            ));
        }
        Ok(())
    }

    fn schema_owns(
        &mut self,
        schema: &crate::compiler::TypeSchema,
        depth: usize,
    ) -> VmResult<bool> {
        use crate::compiler::TypeSchema;
        self.charge(depth)?;
        let next = depth + 1;
        match schema {
            TypeSchema::Resource(_) => Ok(true),
            TypeSchema::Optional(inner)
            | TypeSchema::Option(inner)
            | TypeSchema::Array(inner)
            | TypeSchema::Map(inner) => self.schema_owns(inner, next),
            TypeSchema::ArrayTuple(items) => {
                let mut owned = false;
                for item in items {
                    owned |= self.schema_owns(item, next)?;
                }
                Ok(owned)
            }
            TypeSchema::ArrayTupleRest { prefix, rest } => {
                let mut owned = self.schema_owns(rest, next)?;
                for item in prefix {
                    owned |= self.schema_owns(item, next)?;
                }
                Ok(owned)
            }
            TypeSchema::Object(fields) => {
                let mut owned = false;
                for field in fields.values() {
                    owned |= self.schema_owns(field, next)?;
                }
                Ok(owned)
            }
            TypeSchema::Result { ok, err } => {
                let ok_owned = self.schema_owns(ok, next)?;
                let err_owned = self.schema_owns(err, next)?;
                Ok(ok_owned || err_owned)
            }
            TypeSchema::Callable { params, result } => {
                for param in params {
                    self.schema_owns(param, next)?;
                }
                self.schema_owns(result, next)?;
                Ok(false)
            }
            TypeSchema::Named(name, args) => {
                if !self.active_named.insert(name.clone()) {
                    return Err(VmError::InvalidFrameState("cleanup named schema is cyclic"));
                }
                let resolved = self.lookup.body(name, args);
                let owned = match resolved {
                    Some((body, _)) => self.schema_owns(&body, next)?,
                    None => {
                        self.active_named.remove(name);
                        return Err(VmError::InvalidFrameState(
                            "cleanup named schema is unresolved or has the wrong arity",
                        ));
                    }
                };
                self.active_named.remove(name);
                Ok(owned)
            }
            TypeSchema::Unknown
            | TypeSchema::Null
            | TypeSchema::Unit
            | TypeSchema::Int
            | TypeSchema::Float
            | TypeSchema::Number
            | TypeSchema::Bool
            | TypeSchema::String
            | TypeSchema::Bytes
            | TypeSchema::GenericParam(_) => Ok(false),
        }
    }

    fn note_handle(&mut self, raw: u64, key: &crate::ResourceTypeKey) -> VmResult<()> {
        if self.out.len() >= RET_CLEANUP_MAX_HANDLES {
            return Err(VmError::InvalidFrameState(
                "cleanup walk exceeded resource budget",
            ));
        }
        if !self.seen_handles.insert(raw) {
            return Err(VmError::InvalidFrameState(
                "cleanup plan has duplicate resource ownership",
            ));
        }
        self.out.push((raw, key.clone()));
        Ok(())
    }

    fn walk(
        &mut self,
        value: &Value,
        schema: &crate::compiler::TypeSchema,
        depth: usize,
    ) -> VmResult<()> {
        use crate::compiler::TypeSchema;
        if let Some(ptr) = container_identity(value)
            && !self.seen_containers.insert((ptr, schema.clone()))
        {
            return Ok(());
        }
        self.charge(depth)?;
        let next = depth + 1;
        match schema {
            TypeSchema::Resource(key) => match value {
                Value::Int(raw) if *raw > 0 => self.note_handle(*raw as u64, key),
                other => Err(VmError::HostError(format!(
                    "Err cleanup expected a resource handle, got {other:?}"
                ))),
            },
            TypeSchema::Optional(inner) => {
                if matches!(value, Value::Null) {
                    return Ok(());
                }
                self.walk(value, inner, next)
            }
            TypeSchema::Option(inner) => {
                let (some, payload) = crate::option::payload(value)?;
                if !some {
                    return Ok(());
                }
                let Some(payload) = payload else {
                    if matches!(inner.as_ref(), TypeSchema::Unit) {
                        return Ok(());
                    }
                    return Err(VmError::HostError(
                        "Err cleanup expected an Option Some payload".to_string(),
                    ));
                };
                self.walk(payload, inner, next)
            }
            TypeSchema::Array(inner) => {
                let Value::Array(items) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected an array owning resources".to_string(),
                    ));
                };
                for item in items.iter() {
                    self.walk(item, inner, next)?;
                }
                Ok(())
            }
            TypeSchema::ArrayTuple(items_schema) => {
                let Value::Array(items) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected a tuple owning resources".to_string(),
                    ));
                };
                if items.len() != items_schema.len() {
                    return Err(VmError::InvalidFrameState(
                        "cleanup tuple length does not match its schema",
                    ));
                }
                for (item, item_schema) in items.iter().zip(items_schema.iter()) {
                    self.walk(item, item_schema, next)?;
                }
                Ok(())
            }
            TypeSchema::ArrayTupleRest { prefix, rest } => {
                let Value::Array(items) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected a tuple owning resources".to_string(),
                    ));
                };
                if items.len() < prefix.len() {
                    return Err(VmError::InvalidFrameState(
                        "cleanup tuple is shorter than its prefix",
                    ));
                }
                for (item, item_schema) in items.iter().zip(prefix.iter()) {
                    self.walk(item, item_schema, next)?;
                }
                for item in items.iter().skip(prefix.len()) {
                    self.walk(item, rest, next)?;
                }
                Ok(())
            }
            TypeSchema::Map(inner) => {
                let Value::Map(map) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected a map owning resources".to_string(),
                    ));
                };
                for (_, item) in map.iter() {
                    self.walk(item, inner, next)?;
                }
                Ok(())
            }
            TypeSchema::Object(fields) => {
                let Value::Map(map) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected an object owning resources".to_string(),
                    ));
                };
                let mut names = fields.keys().collect::<Vec<_>>();
                names.sort_unstable();
                for name in names {
                    let Some(field) = map.get(&Value::string(name)) else {
                        return Err(VmError::InvalidFrameState(
                            "cleanup object is missing a declared field",
                        ));
                    };
                    self.walk(field, &fields[name], next)?;
                }
                Ok(())
            }
            TypeSchema::Named(name, args) => {
                if !self.active_named.insert(name.clone()) {
                    return Err(VmError::InvalidFrameState("cleanup named schema is cyclic"));
                }
                let Some((body, _)) = self.lookup.body(name, args) else {
                    self.active_named.remove(name);
                    return Err(VmError::InvalidFrameState(
                        "cleanup named schema is unresolved or has the wrong arity",
                    ));
                };
                let result = self.walk(value, &body, next);
                self.active_named.remove(name);
                result
            }
            TypeSchema::Result { ok, err } => {
                let Value::Map(map) = value else {
                    return Err(VmError::HostError(
                        "Err cleanup expected a Result map".to_string(),
                    ));
                };
                let tag = map.get(&Value::string("tag")).cloned();
                let payload = map
                    .get(&Value::string("payload"))
                    .cloned()
                    .unwrap_or(Value::Null);
                match tag {
                    Some(Value::Bool(true)) => self.walk(&payload, ok, next),
                    Some(Value::Bool(false)) => self.walk(&payload, err, next),
                    _ => Err(VmError::HostError(
                        "Err cleanup Result is missing a bool tag".to_string(),
                    )),
                }
            }
            TypeSchema::Callable { .. }
            | TypeSchema::Unknown
            | TypeSchema::Null
            | TypeSchema::Unit
            | TypeSchema::Int
            | TypeSchema::Float
            | TypeSchema::Number
            | TypeSchema::Bool
            | TypeSchema::String
            | TypeSchema::Bytes
            | TypeSchema::GenericParam(_) => Ok(()),
        }
    }
}

fn container_identity(value: &Value) -> Option<usize> {
    match value {
        Value::Array(items) => Some(Arc::as_ptr(items) as usize),
        Value::Map(map) => Some(Arc::as_ptr(map) as usize),
        _ => None,
    }
}
