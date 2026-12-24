use std::collections::{HashMap, hash_map};
use std::fmt;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::{Arc, OnceLock};

use crate::compiler::{StructDecl, TypeSchema};
use crate::host_api::HostImportSchema;

/// Bytecode ABI version used for VM-internal cache identity (JIT trace cache,
/// program cache keys). The VMBC wire format version lives in `src/vmbc.rs`;
/// both current formats use version 14 and catalog fingerprint v3.
pub const BYTECODE_ABI_VERSION: u16 = 14;

pub type SharedString = Arc<String>;
pub type SharedBytes = Arc<Vec<u8>>;
pub type SharedArray = Arc<Vec<Value>>;
pub type SharedMap = Arc<VmMap>;
pub type SharedCallable = Arc<CallableValue>;
pub type SharedCaptureCell = Arc<std::sync::Mutex<Value>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallableKind {
    FunctionItem,
    Closure,
    HostFunction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum CaptureBindingMode {
    Copy = 0,
    Borrow = 1,
    BorrowMut = 2,
    Move = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallableTarget {
    ScriptFunction(u32),
    HostImport(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScriptFunction {
    pub entry_ip: u32,
    pub end_ip: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallablePrototype {
    pub kind: CallableKind,
    pub target: CallableTarget,
    pub arity: u8,
    pub frame_local_count: usize,
    pub parameter_slots: Vec<u16>,
    pub capture_source_slots: Vec<u16>,
    pub capture_slots: Vec<u16>,
    pub capture_modes: Vec<CaptureBindingMode>,
    pub self_slot: Option<u16>,
    pub schema: Option<TypeSchema>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionRegion {
    pub start_ip: u32,
    pub end_ip: u32,
    pub prototype_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RootCallableBinding {
    pub local_slot: u16,
    pub prototype_id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExportedCallable {
    pub name: String,
    pub local_slot: u16,
}

#[derive(Debug)]
pub struct CallableEnvironment {
    #[allow(dead_code)]
    pub(crate) cells: std::sync::Mutex<Vec<SharedCaptureCell>>,
}

#[derive(Clone, Debug)]
pub struct CallableValue {
    pub prototype_id: u32,
    pub kind: CallableKind,
    pub env: Option<Arc<CallableEnvironment>>,
}

type VmMapStorage = HashMap<MapKey, Value, BuildHasherDefault<StableHasher>>;

/// Runtime map storage for VM values.
///
/// Keys and values may be any runtime [`Value`]. Key equality is hybrid:
/// scalars, strings, and bytes compare by value, while arrays and maps compare by
/// heap-object identity. Float keys use canonicalized IEEE bits: `0.0` /
/// `-0.0` are treated as the same key, while `NaN` keys only compare equal
/// when their bit patterns match. Duplicate inserts overwrite the prior value
/// for the same key.
///
/// Heap-backed keys remain stable after insertion. Values are reference-counted
/// and container writes detach before mutation, so later writes through an
/// alias create a new heap object instead of mutating a key already stored in
/// the map.
#[derive(Clone, Default)]
pub struct VmMap {
    entries: VmMapStorage,
    cached_len: usize,
}

#[derive(Clone, Debug)]
struct MapKey(Value);

pub struct VmMapIter<'a> {
    inner: hash_map::Iter<'a, MapKey, Value>,
}

pub struct VmMapIntoIter {
    inner: hash_map::IntoIter<MapKey, Value>,
}

#[derive(Default)]
pub(crate) struct StableHasher(u64);

impl Hasher for StableHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;

        if self.0 == 0 {
            self.0 = OFFSET_BASIS;
        }
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(PRIME);
        }
    }
}

impl VmMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_entries(entries: Vec<(Value, Value)>) -> Self {
        let mut out = Self::new();
        for (key, value) in entries {
            out.insert(key, value);
        }
        out
    }

    pub fn len(&self) -> usize {
        debug_assert_eq!(self.cached_len, self.entries.len());
        self.cached_len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> VmMapIter<'_> {
        VmMapIter {
            inner: self.entries.iter(),
        }
    }

    pub fn get(&self, key: &Value) -> Option<&Value> {
        self.entries.get(&MapKey::new(key.clone()))
    }

    pub fn insert(&mut self, key: Value, value: Value) -> Option<Value> {
        let replaced = self.entries.insert(MapKey::new(key), value);
        self.cached_len = self.entries.len();
        replaced
    }

    pub fn remove(&mut self, key: &Value) -> Option<Value> {
        let removed = self.entries.remove(&MapKey::new(key.clone()));
        self.cached_len = self.entries.len();
        removed
    }
}

#[allow(dead_code)]
pub(crate) fn vm_map_len_field_offset() -> usize {
    std::mem::offset_of!(VmMap, cached_len)
}

impl From<Vec<(Value, Value)>> for VmMap {
    fn from(value: Vec<(Value, Value)>) -> Self {
        Self::from_entries(value)
    }
}

impl IntoIterator for VmMap {
    type Item = (Value, Value);
    type IntoIter = VmMapIntoIter;

    fn into_iter(self) -> Self::IntoIter {
        VmMapIntoIter {
            inner: self.entries.into_iter(),
        }
    }
}

impl<'a> IntoIterator for &'a VmMap {
    type Item = (&'a Value, &'a Value);
    type IntoIter = VmMapIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl fmt::Debug for VmMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl PartialEq for VmMap {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for VmMap {}

impl MapKey {
    fn new(value: Value) -> Self {
        Self(value)
    }

    fn value(&self) -> &Value {
        &self.0
    }

    fn into_value(self) -> Value {
        self.0
    }
}

impl PartialEq for MapKey {
    fn eq(&self, other: &Self) -> bool {
        map_key_eq(&self.0, &other.0)
    }
}

impl Eq for MapKey {}

impl Hash for MapKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_map_key(&self.0, state);
    }
}

impl<'a> Iterator for VmMapIter<'a> {
    type Item = (&'a Value, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(key, value)| (key.value(), value))
    }
}

impl Iterator for VmMapIntoIter {
    type Item = (Value, Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.inner
            .next()
            .map(|(key, value)| (key.into_value(), value))
    }
}

fn hash_map_key(value: &Value, state: &mut impl Hasher) {
    match value {
        Value::Null => {
            6u8.hash(state);
        }
        Value::Int(value) => {
            0u8.hash(state);
            value.hash(state);
        }
        Value::Float(value) => {
            1u8.hash(state);
            canonical_float_key_bits(*value).hash(state);
        }
        Value::Bool(value) => {
            2u8.hash(state);
            value.hash(state);
        }
        Value::String(value) => {
            3u8.hash(state);
            value.hash(state);
        }
        Value::Bytes(value) => {
            4u8.hash(state);
            value.hash(state);
        }
        Value::Array(values) => {
            5u8.hash(state);
            Arc::as_ptr(values).hash(state);
        }
        Value::Map(entries) => {
            6u8.hash(state);
            Arc::as_ptr(entries).hash(state);
        }
        Value::Callable(callable) => {
            7u8.hash(state);
            callable.prototype_id.hash(state);
            callable.kind.hash(state);
            callable.env.as_ref().map(Arc::as_ptr).hash(state);
        }
    }
}

fn map_key_eq(lhs: &Value, rhs: &Value) -> bool {
    match (lhs, rhs) {
        (Value::Null, Value::Null) => true,
        (Value::Int(lhs), Value::Int(rhs)) => lhs == rhs,
        (Value::Float(lhs), Value::Float(rhs)) => {
            canonical_float_key_bits(*lhs) == canonical_float_key_bits(*rhs)
        }
        (Value::Bool(lhs), Value::Bool(rhs)) => lhs == rhs,
        (Value::String(lhs), Value::String(rhs)) => lhs == rhs,
        (Value::Bytes(lhs), Value::Bytes(rhs)) => lhs == rhs,
        (Value::Array(lhs), Value::Array(rhs)) => Arc::ptr_eq(lhs, rhs),
        (Value::Map(lhs), Value::Map(rhs)) => Arc::ptr_eq(lhs, rhs),
        (Value::Callable(lhs), Value::Callable(rhs)) => callable_value_eq(lhs, rhs),
        _ => false,
    }
}

/// Hash a value structurally for VM-internal cache keys.
///
/// The hasher itself is a small deterministic 64-bit FNV-1a-style accumulator.
/// Arrays hash recursively in order and maps hash recursively without caring
/// about entry order, so the result is stable across allocations.
#[allow(dead_code)]
pub(crate) fn hash_value(value: &Value, state: &mut impl Hasher) {
    match value {
        Value::Null => {
            6u8.hash(state);
        }
        Value::Int(value) => {
            0u8.hash(state);
            value.hash(state);
        }
        Value::Float(value) => {
            1u8.hash(state);
            canonical_float_key_bits(*value).hash(state);
        }
        Value::Bool(value) => {
            2u8.hash(state);
            value.hash(state);
        }
        Value::String(value) => {
            3u8.hash(state);
            value.hash(state);
        }
        Value::Bytes(value) => {
            4u8.hash(state);
            value.hash(state);
        }
        Value::Array(values) => {
            5u8.hash(state);
            values.len().hash(state);
            for value in values.iter() {
                hash_value(value, state);
            }
        }
        Value::Map(entries) => {
            6u8.hash(state);
            entries.len().hash(state);
            let mut entry_hashes = entries
                .iter()
                .map(|(key, value)| {
                    let mut entry_hasher = StableHasher::default();
                    hash_value(key, &mut entry_hasher);
                    hash_value(value, &mut entry_hasher);
                    entry_hasher.finish()
                })
                .collect::<Vec<_>>();
            entry_hashes.sort_unstable();
            for entry_hash in entry_hashes {
                entry_hash.hash(state);
            }
        }
        Value::Callable(callable) => {
            7u8.hash(state);
            callable.prototype_id.hash(state);
            callable.kind.hash(state);
            callable.env.as_ref().map(Arc::as_ptr).hash(state);
        }
    }
}

fn canonical_float_key_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0f64.to_bits()
    } else {
        value.to_bits()
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    String(SharedString),
    Bytes(SharedBytes),
    Array(SharedArray),
    Map(SharedMap),
    Callable(SharedCallable),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ValueType {
    Unknown = 0,
    Null = 1,
    Int = 2,
    Float = 3,
    Bool = 4,
    String = 5,
    Bytes = 6,
    Array = 7,
    Map = 8,
    Callable = 9,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeMap {
    pub strict_types: bool,
    pub local_types: Vec<ValueType>,
    pub local_schemas: Vec<Option<TypeSchema>>,
    pub callable_slots: Vec<bool>,
    pub optional_slots: Vec<bool>,
    pub operand_types: HashMap<usize, (ValueType, ValueType)>,
}

impl Value {
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(Arc::new(value.into()))
    }

    pub fn array(values: Vec<Value>) -> Self {
        Self::Array(Arc::new(values))
    }

    pub fn bytes(value: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(Arc::new(value.into()))
    }

    pub fn map(entries: Vec<(Value, Value)>) -> Self {
        Self::Map(Arc::new(VmMap::from(entries)))
    }

    pub fn into_owned_string(self) -> Result<String, Self> {
        match self {
            Self::String(value) => Ok(unwrap_or_clone_shared(value)),
            other => Err(other),
        }
    }

    pub fn into_owned_array(self) -> Result<Vec<Value>, Self> {
        match self {
            Self::Array(values) => Ok(unwrap_or_clone_shared(values)),
            other => Err(other),
        }
    }

    pub fn into_owned_bytes(self) -> Result<Vec<u8>, Self> {
        match self {
            Self::Bytes(value) => Ok(unwrap_or_clone_shared(value)),
            other => Err(other),
        }
    }

    pub fn into_owned_map(self) -> Result<VmMap, Self> {
        match self {
            Self::Map(entries) => Ok(unwrap_or_clone_shared(entries)),
            other => Err(other),
        }
    }
}

pub(crate) fn unwrap_or_clone_shared<T: Clone>(value: Arc<T>) -> T {
    match Arc::try_unwrap(value) {
        Ok(inner) => inner,
        Err(shared) => (*shared).clone(),
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Int(lhs), Self::Int(rhs)) => lhs == rhs,
            (Self::Float(lhs), Self::Float(rhs)) => lhs == rhs,
            (Self::Bool(lhs), Self::Bool(rhs)) => lhs == rhs,
            (Self::String(lhs), Self::String(rhs)) => lhs == rhs,
            (Self::Bytes(lhs), Self::Bytes(rhs)) => lhs == rhs,
            (Self::Array(lhs), Self::Array(rhs)) => lhs == rhs,
            (Self::Map(lhs), Self::Map(rhs)) => lhs == rhs,
            (Self::Callable(lhs), Self::Callable(rhs)) => callable_value_eq(lhs, rhs),
            _ => false,
        }
    }
}

fn callable_value_eq(lhs: &CallableValue, rhs: &CallableValue) -> bool {
    if lhs.prototype_id != rhs.prototype_id || lhs.kind != rhs.kind {
        return false;
    }
    match (&lhs.env, &rhs.env) {
        (None, None) => true,
        (Some(lhs), Some(rhs)) => Arc::ptr_eq(lhs, rhs),
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostImport {
    pub name: String,
    pub arity: u8,
    pub return_type: ValueType,
}

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct DecodedInstructionData {
    pub(crate) ldc_values: Box<[Option<Value>]>,
    pub(crate) jump_targets: Box<[Option<usize>]>,
    pub(crate) valid_jump_targets: Box<[bool]>,
    pub(crate) local_indices: Box<[Option<u8>]>,
}

impl DecodedInstructionData {
    fn build(program: &Program) -> Self {
        let mut ldc_values = vec![None; program.code.len()];
        let mut jump_targets = vec![None; program.code.len()];
        let mut valid_jump_targets = vec![false; program.code.len()];
        let mut local_indices = vec![None; program.code.len()];
        let mut ip = 0usize;
        while ip < program.code.len() {
            let opcode = match OpCode::try_from(program.code[ip]) {
                Ok(opcode) => opcode,
                Err(_) => break,
            };
            match opcode {
                OpCode::Ldc => {
                    if let Some(raw_index) = read_u32_at(&program.code, ip + 1)
                        && let Some(value) = program.constants.get(raw_index as usize)
                    {
                        ldc_values[ip] = Some(value.clone());
                    }
                }
                OpCode::Br | OpCode::Brfalse => {
                    if let Some(target) =
                        read_u32_at(&program.code, ip + 1).map(|target| target as usize)
                    {
                        jump_targets[ip] = Some(target);
                        if target >= program.code.len() {
                            ip = ip.saturating_add(1 + opcode.operand_len());
                            continue;
                        }
                        let source_owner = program
                            .function_regions
                            .iter()
                            .find(|region| {
                                region.start_ip as usize <= ip && ip < region.end_ip as usize
                            })
                            .and_then(|region| region.prototype_id);
                        let target_owner = program
                            .function_regions
                            .iter()
                            .find(|region| {
                                region.start_ip as usize <= target
                                    && target < region.end_ip as usize
                            })
                            .and_then(|region| region.prototype_id);
                        if source_owner == target_owner {
                            valid_jump_targets[ip] = true;
                        }
                    }
                }
                OpCode::Ldloc | OpCode::Stloc => {
                    if let Some(index) = program.code.get(ip + 1).copied() {
                        local_indices[ip] = Some(index);
                    }
                }
                _ => {}
            }
            ip = ip.saturating_add(1 + opcode.operand_len());
        }
        Self {
            ldc_values: ldc_values.into_boxed_slice(),
            jump_targets: jump_targets.into_boxed_slice(),
            valid_jump_targets: valid_jump_targets.into_boxed_slice(),
            local_indices: local_indices.into_boxed_slice(),
        }
    }
}

/// One owned local closed when a specific Err `Ret` runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetCleanupLocal {
    pub slot: u16,
    pub schema: crate::compiler::TypeSchema,
}

/// Cleanup metadata for one Err-path `Ret` opcode site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetCleanupPlan {
    pub site: u32,
    pub locals: Vec<RetCleanupLocal>,
}

/// One appended fragment addressable as a synthetic zero-arity script entry.
///
/// The entry record is immutable program metadata: it is appended by
/// [`Program::append_fragment`] and never serialized. All ids and ips in this
/// record are already expressed in the *merged* program's id space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragmentEntry {
    /// Prototype id of the synthetic zero-arity entry callable.
    pub prototype_id: u32,
    /// Prototype-id range owned by this fragment's own callables. The synthetic
    /// entry prototype sits immediately after this range and is excluded.
    pub prototypes: std::ops::Range<u32>,
    /// Constant-id range owned by this fragment.
    pub constants: std::ops::Range<u32>,
    /// Code range of the fragment's root statement list.
    pub code: std::ops::Range<u32>,
    /// Frame local count the entry must be called with.
    pub local_count: usize,
    /// Root callable bindings owned by this entry (ids already relocated).
    pub root_callable_bindings: Vec<RootCallableBinding>,
    /// Fragment debug line table, shifts already applied to line offsets.
    pub debug: Option<crate::debug_info::DebugInfo>,
    /// `Some(name)` when the caller labelled the fragment (diagnostics only).
    pub label: Option<Box<str>>,
}

/// Result of a successful [`Program::append_fragment`] merge.
#[derive(Clone, Debug)]
pub struct AppendedProgram {
    pub program: Program,
    pub entry: FragmentEntry,
}

/// Per-VM growth budget for appended fragments. Checked by
/// [`Program::append_fragment`] against the sums of the records already
/// present on the program, so repeated appends cannot grow without bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragmentBudget {
    pub max_entries: usize,
    pub max_appended_code_bytes: usize,
    pub max_appended_prototypes: usize,
    pub max_appended_constants: usize,
}

impl Default for FragmentBudget {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_appended_code_bytes: 1024 * 1024,
            max_appended_prototypes: 4096,
            max_appended_constants: 65536,
        }
    }
}

/// Append-time failures. Deliberately independent of `VmError` so the merge
/// stays usable by artifact-layer users (`pd-vm-nostd`, `vmbc`) that never
/// construct a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppendError {
    /// A relocated index would exceed its operand width.
    IndexOverflow { what: &'static str, index: u64 },
    /// An integer id or ip would overflow the program's operand space.
    ProgramTooLarge(&'static str),
    /// The fragment contains an opcode this ISA does not define.
    InvalidOpcode(u8),
    /// The fragment's code ends inside an instruction operand.
    TruncatedCode,
    /// A fragment-local jump leaves the fragment's code or does not land on an
    /// instruction boundary.
    InvalidJumpTarget { target: u32 },
    /// A `CallScript`/host-callable target is outside the fragment's own id
    /// space.
    InvalidCallablePrototype(u32),
    /// A `Call` operand or host-callable target names a fragment import index
    /// the fragment's own import table does not declare.
    InvalidHostImport(usize),
    /// A fragment import matches more than one already-merged import identity
    /// under schema-aware adoption rules. A missing side is only adoptable when
    /// the candidate set is unambiguous; the merge never picks the first match
    /// because that would relocate the fragment's call onto an arbitrary
    /// overload.
    AmbiguousHostImport { name: Box<str>, candidates: usize },
    /// Two fragments (or a fragment and the parent) declare one struct name
    /// with different shapes. Merging is fail-closed, never "last wins". The
    /// name is the declared type when provenance exists, otherwise the
    /// internal key.
    NamedStructConflict(Box<str>),
    /// A program's declared-name provenance disagrees with its guest decl
    /// table (an entry with no matching declaration). This is a compiler bug,
    /// never a silent fallback.
    NamedStructProvenance(Box<str>),
    /// An entry or appended prototype frame exceeds per-frame local limits.
    FrameLocalLimit { requested: usize, limit: usize },
    /// A caller-configured append budget was exceeded.
    BudgetExceeded {
        what: &'static str,
        requested: usize,
        limit: usize,
    },
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppendError::IndexOverflow { what, index } => {
                write!(f, "relocated {what} index {index} overflows its operand")
            }
            AppendError::ProgramTooLarge(what) => write!(f, "program id space exhausted: {what}"),
            AppendError::InvalidOpcode(opcode) => {
                write!(f, "fragment contains invalid opcode 0x{opcode:02X}")
            }
            AppendError::TruncatedCode => write!(f, "fragment code ends inside an instruction"),
            AppendError::InvalidJumpTarget { target } => {
                write!(f, "fragment jump target {target} is invalid")
            }
            AppendError::InvalidCallablePrototype(id) => {
                write!(f, "fragment call targets unknown prototype {id}")
            }
            AppendError::InvalidHostImport(index) => {
                write!(f, "fragment call targets unknown host import {index}")
            }
            AppendError::AmbiguousHostImport { name, candidates } => write!(
                f,
                "fragment host import '{name}' matches {candidates} merged import identities; a full catalog schema is required to adopt an overloaded import"
            ),
            AppendError::NamedStructConflict(name) => {
                write!(f, "conflicting named struct declaration '{name}'")
            }
            AppendError::NamedStructProvenance(name) => {
                write!(
                    f,
                    "guest type provenance names '{name}', which has no declaration"
                )
            }
            AppendError::FrameLocalLimit { requested, limit } => {
                write!(f, "frame local count {requested} exceeds limit {limit}")
            }
            AppendError::BudgetExceeded {
                what,
                requested,
                limit,
            } => write!(
                f,
                "fragment budget exceeded for {what}: requested {requested}, limit {limit}"
            ),
        }
    }
}

impl std::error::Error for AppendError {}

/// Builtin call ids occupy `0xFF8C..=0xFFFF`; host-import slots live below.
const FIRST_BUILTIN_CALL_INDEX: u16 = 0xFF8C;

/// Hard upper bound for a single interpreter frame's local slots.
///
/// This is deliberately below the wire-format count ceiling: metadata may be
/// decoded without allocating a frame, but runtime construction and calls must
/// never turn an untrusted/programmatic count into an unbounded local vector.
pub const MAX_FRAME_LOCAL_COUNT: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Program {
    pub constants: Vec<Value>,
    pub code: Vec<u8>,
    pub local_count: usize,
    pub imports: Vec<HostImport>,
    /// Full catalog identity for each import, aligned with [`Self::imports`].
    /// `Program::new` and legacy bytecode decoders leave this empty, which
    /// keeps their name/arity bindings available for non-overloaded hosts.
    ///
    /// This is crate-visible storage rather than a new public struct field: the
    /// existing private instruction caches already mean that downstream crates
    /// cannot construct `Program` with a struct literal. Keeping this field
    /// non-public avoids expanding the public layout while exposing the
    /// semantic metadata through [`Self::host_import_schemas`].
    pub(crate) host_import_schemas: Vec<Option<HostImportSchema>>,
    /// Compiler struct declarations used to expand guest `TypeSchema::Named`
    /// at runtime. Host catalog bodies stay on the bound registry table and
    /// win on name lookup; missing names still fail closed.
    pub(crate) named_struct_decls: HashMap<String, StructDecl>,
    /// Declaration-side source spelling for every key in
    /// [`Self::named_struct_decls`], keyed by that internal name.
    ///
    /// Retained from the compiler's guest-type remap so that
    /// [`Self::append_fragment`] can key the merge on the declared type rather
    /// than on a compile-local rank id. Populated whether or not the declaring
    /// compile had a parser semantic index (synthetic/lowered realm kernels
    /// included) and whether or not the declaration has a parser span. Empty
    /// for VMBC-decoded, hand-built, and plugin programs, which keeps their
    /// merge behavior on the legacy key-only rule. Crate-visible for the same
    /// reason as `host_import_schemas`; behavior is exposed through
    /// [`Self::guest_type_declared_names`].
    pub(crate) guest_type_declared_names: HashMap<String, String>,
    pub debug: Option<crate::debug_info::DebugInfo>,
    pub type_map: Option<TypeMap>,
    pub script_functions: Vec<ScriptFunction>,
    pub callable_prototypes: Vec<CallablePrototype>,
    pub function_regions: Vec<FunctionRegion>,
    pub root_callable_bindings: Vec<RootCallableBinding>,
    pub exported_callables: Vec<ExportedCallable>,
    /// Err-path `Ret` sites and the owned locals to close before frame drain.
    /// Empty for programs that do not use `?`.
    pub(crate) ret_cleanups: Vec<RetCleanupPlan>,
    /// Append records for synthetic fragment entries, in append order. Empty
    /// for every program that never merged a fragment. Not serialized: the
    /// merged id space is in-process only.
    fragment_entries: Vec<FragmentEntry>,
    #[allow(dead_code)]
    decoded_instruction_data_cache: Arc<OnceLock<Arc<DecodedInstructionData>>>,
    operand_type_hints_cache: Arc<OnceLock<Option<Arc<[u8]>>>>,
}

impl Program {
    pub fn new(constants: Vec<Value>, code: Vec<u8>) -> Self {
        let local_count = infer_local_count_from_code(&code);
        Self {
            constants,
            code,
            local_count,
            imports: Vec::new(),
            host_import_schemas: Vec::new(),
            named_struct_decls: HashMap::new(),
            guest_type_declared_names: HashMap::new(),
            debug: None,
            type_map: None,
            script_functions: Vec::new(),
            callable_prototypes: Vec::new(),
            function_regions: Vec::new(),
            root_callable_bindings: Vec::new(),
            exported_callables: Vec::new(),
            ret_cleanups: Vec::new(),
            fragment_entries: Vec::new(),
            decoded_instruction_data_cache: Arc::new(OnceLock::new()),
            operand_type_hints_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_debug(
        constants: Vec<Value>,
        code: Vec<u8>,
        debug: Option<crate::debug_info::DebugInfo>,
    ) -> Self {
        let local_count = infer_local_count_from_code(&code);
        Self {
            constants,
            code,
            local_count,
            imports: Vec::new(),
            host_import_schemas: Vec::new(),
            named_struct_decls: HashMap::new(),
            guest_type_declared_names: HashMap::new(),
            debug,
            type_map: None,
            script_functions: Vec::new(),
            callable_prototypes: Vec::new(),
            function_regions: Vec::new(),
            root_callable_bindings: Vec::new(),
            exported_callables: Vec::new(),
            ret_cleanups: Vec::new(),
            fragment_entries: Vec::new(),
            decoded_instruction_data_cache: Arc::new(OnceLock::new()),
            operand_type_hints_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_imports_and_debug(
        constants: Vec<Value>,
        code: Vec<u8>,
        imports: Vec<HostImport>,
        debug: Option<crate::debug_info::DebugInfo>,
    ) -> Self {
        let local_count = infer_local_count_from_code(&code);
        Self {
            constants,
            code,
            local_count,
            imports,
            host_import_schemas: Vec::new(),
            named_struct_decls: HashMap::new(),
            guest_type_declared_names: HashMap::new(),
            debug,
            type_map: None,
            script_functions: Vec::new(),
            callable_prototypes: Vec::new(),
            function_regions: Vec::new(),
            root_callable_bindings: Vec::new(),
            exported_callables: Vec::new(),
            ret_cleanups: Vec::new(),
            fragment_entries: Vec::new(),
            decoded_instruction_data_cache: Arc::new(OnceLock::new()),
            operand_type_hints_cache: Arc::new(OnceLock::new()),
        }
    }

    /// Attaches the full selected catalog schema to every host import.
    ///
    /// The metadata is checked before it is stored so a caller cannot leave a
    /// partially aligned program behind. Runtime binding uses this identity
    /// rather than reducing an overload to name and arity.
    pub fn with_host_import_schemas(
        mut self,
        schemas: Vec<HostImportSchema>,
    ) -> Result<Self, String> {
        if schemas.len() != self.imports.len() {
            return Err(format!(
                "host import schema count {} does not match import count {}",
                schemas.len(),
                self.imports.len()
            ));
        }
        crate::host_api::validate_host_import_schemas(&schemas)
            .map_err(|error| format!("invalid host import schema collection: {error}"))?;
        for (index, (import, schema)) in self.imports.iter().zip(schemas.iter()).enumerate() {
            schema
                .validate()
                .map_err(|error| format!("host import schema {index} is invalid: {error}"))?;
            if schema.name != import.name {
                return Err(format!(
                    "host import schema {index} names `{}` but import names `{}`",
                    schema.name, import.name
                ));
            }
            if schema.arity() != import.arity as usize {
                return Err(format!(
                    "host import schema {index} has arity {} but import has arity {}",
                    schema.arity(),
                    import.arity
                ));
            }
        }
        self.host_import_schemas = schemas.into_iter().map(Some).collect();
        Ok(self)
    }

    /// Returns the complete catalog identity retained for each host import.
    ///
    /// An empty slice means that the program uses legacy name/arity imports or
    /// was built without catalog metadata. When non-empty it is aligned with
    /// [`Self::imports`] and retains every parameter, passing mode, nested
    /// schema, return schema, and catalog fingerprint.
    pub fn host_import_schemas(&self) -> &[Option<HostImportSchema>] {
        &self.host_import_schemas
    }

    /// Attaches compiler-selected schemas while retaining legacy imports that
    /// have no catalog metadata. Codegen keeps this vector aligned with
    /// `imports`; VMBC is responsible for serializing the optional entries.
    pub(crate) fn with_optional_host_import_schemas(
        mut self,
        schemas: Vec<Option<HostImportSchema>>,
    ) -> Self {
        debug_assert_eq!(schemas.len(), self.imports.len());
        self.host_import_schemas = schemas;
        self
    }

    /// Attaches compiler struct declarations used to expand guest Named
    /// schemas at runtime. Host catalog bodies remain on the registry table.
    pub(crate) fn with_named_struct_decls(
        mut self,
        named_struct_decls: HashMap<String, StructDecl>,
    ) -> Self {
        self.named_struct_decls = named_struct_decls;
        self
    }

    /// Attaches declared-name provenance for the transported guest decls.
    /// Keys must equal [`Self::named_struct_decls`]' keys; the append seam
    /// fails closed on disagreement.
    pub(crate) fn with_guest_type_declared_names(
        mut self,
        guest_type_declared_names: HashMap<String, String>,
    ) -> Self {
        self.guest_type_declared_names = guest_type_declared_names;
        self
    }

    /// Declared source spelling for every guest type on this program, keyed by
    /// internal name. Empty when the program carries no provenance (decoded or
    /// hand-built programs), which selects the legacy key-only merge rule.
    pub fn guest_type_declared_names(&self) -> &HashMap<String, String> {
        &self.guest_type_declared_names
    }

    /// Guest/source named-struct declarations transported on this program.
    ///
    /// Host catalog structs are not included; they stay on the bound registry
    /// table and fail closed when that table is absent.
    pub fn named_struct_decls(&self) -> &HashMap<String, StructDecl> {
        &self.named_struct_decls
    }

    pub fn with_local_count(mut self, local_count: usize) -> Self {
        self.local_count = local_count;
        self
    }

    pub fn with_type_map(mut self, type_map: TypeMap) -> Self {
        self.type_map = Some(type_map);
        self.operand_type_hints_cache = Arc::new(OnceLock::new());
        self
    }

    pub fn with_callable_metadata(
        mut self,
        script_functions: Vec<ScriptFunction>,
        callable_prototypes: Vec<CallablePrototype>,
        function_regions: Vec<FunctionRegion>,
        root_callable_bindings: Vec<RootCallableBinding>,
    ) -> Self {
        self.script_functions = script_functions;
        self.callable_prototypes = callable_prototypes;
        self.function_regions = function_regions;
        self.root_callable_bindings = root_callable_bindings;
        self
    }

    pub fn with_exported_callables(mut self, exported_callables: Vec<ExportedCallable>) -> Self {
        self.exported_callables = exported_callables;
        self
    }

    /// Appended entries in append order. Empty for every program that never
    /// merged a fragment.
    pub fn fragment_entries(&self) -> &[FragmentEntry] {
        &self.fragment_entries
    }

    /// Resolves a prototype id to its append record, when it is a synthetic
    /// fragment entry.
    pub fn fragment_entry(&self, prototype_id: u32) -> Option<&FragmentEntry> {
        self.fragment_entries
            .iter()
            .find(|entry| entry.prototype_id == prototype_id)
    }

    /// Merges `fragment` into this program and returns a new immutable program
    /// whose id space extends this one. `self` is untouched.
    ///
    /// `fragment_locals` is the frame size the fragment's root statement list
    /// expects (the compiler's `CompiledProgram::locals`), not
    /// `fragment.local_count`. Everything appended is numbered after the
    /// parent's ids, so every pre-existing prototype/script/constant/import id
    /// and code ip keeps its value.
    ///
    /// Host imports are merged by identity, not by position: a fragment import
    /// that matches an already-merged import (name, arity, return type and
    /// catalog schema) reuses that slot, and every fragment `Call` /
    /// `CallableTarget::HostImport` operand is relocated onto it. Only a
    /// genuinely new identity extends the table, so appending the same names
    /// again never grows the import table and a plan-bound VM keeps resolving
    /// the same slots.
    pub fn append_fragment(
        &self,
        fragment: Program,
        fragment_locals: usize,
        label: Option<&str>,
        budget: &FragmentBudget,
    ) -> Result<AppendedProgram, AppendError> {
        let parent_entries = self.fragment_entries.clone();
        let appended_entries =
            parent_entries
                .len()
                .checked_add(1)
                .ok_or(AppendError::BudgetExceeded {
                    what: "entries",
                    requested: usize::MAX,
                    limit: budget.max_entries,
                })?;
        if appended_entries > budget.max_entries {
            return Err(AppendError::BudgetExceeded {
                what: "entries",
                requested: appended_entries,
                limit: budget.max_entries,
            });
        }
        let mut appended_code_bytes = fragment.code.len();
        let mut appended_prototypes = fragment
            .callable_prototypes
            .len()
            .checked_add(1)
            .ok_or(AppendError::ProgramTooLarge("callable prototypes"))?;
        let mut appended_constants = fragment.constants.len();
        for entry in &parent_entries {
            appended_code_bytes = appended_code_bytes.checked_add(entry.code.len()).ok_or(
                AppendError::BudgetExceeded {
                    what: "appended code bytes",
                    requested: usize::MAX,
                    limit: budget.max_appended_code_bytes,
                },
            )?;
            appended_prototypes = appended_prototypes
                .checked_add(entry.prototypes.len().saturating_add(1))
                .ok_or(AppendError::ProgramTooLarge("callable prototypes"))?;
            appended_constants = appended_constants
                .checked_add(entry.constants.len())
                .ok_or(AppendError::BudgetExceeded {
                    what: "appended constants",
                    requested: usize::MAX,
                    limit: budget.max_appended_constants,
                })?;
        }
        if appended_code_bytes > budget.max_appended_code_bytes {
            return Err(AppendError::BudgetExceeded {
                what: "appended code bytes",
                requested: appended_code_bytes,
                limit: budget.max_appended_code_bytes,
            });
        }
        if appended_prototypes > budget.max_appended_prototypes {
            return Err(AppendError::BudgetExceeded {
                what: "appended prototypes",
                requested: appended_prototypes,
                limit: budget.max_appended_prototypes,
            });
        }
        if appended_constants > budget.max_appended_constants {
            return Err(AppendError::BudgetExceeded {
                what: "appended constants",
                requested: appended_constants,
                limit: budget.max_appended_constants,
            });
        }

        // Guest type-identity unification. Runs before any relocation reads a
        // schema: prototype (below), cleanup, and decl-body schemas must all
        // observe post-rename names. The declared names are retained on
        // `Program` by the compiler, so this works for lowered/synthetic decls
        // with no parser semantic index or declaration span.
        let mut fragment = fragment;
        let rename_plan = plan_guest_type_renames(self, &fragment, appended_entries)?;
        apply_guest_type_renames(&mut fragment, &rename_plan);

        // Import adoption. A fragment import that names an existing merged
        // import (same name, arity, return type and parameter shape, ignoring
        // the catalog-wide fingerprint) reuses that slot; only genuinely new
        // names extend the table. This must run
        // against the post-rename fragment, and before any relocation reads an
        // import index.
        let import_plan = plan_fragment_imports(self, &fragment)?;

        let delta_code = u32::try_from(self.code.len())
            .map_err(|_| AppendError::ProgramTooLarge("code length"))?;
        let delta_const = u32::try_from(self.constants.len())
            .map_err(|_| AppendError::ProgramTooLarge("constant count"))?;
        let delta_proto = u32::try_from(self.callable_prototypes.len())
            .map_err(|_| AppendError::ProgramTooLarge("callable prototype count"))?;
        let delta_script = u32::try_from(self.script_functions.len())
            .map_err(|_| AppendError::ProgramTooLarge("script function count"))?;

        // Root frame size: the caller-declared locals, the fragment's own
        // inferred/declared count, and every relocated root callable binding,
        // bounded by the same ceiling the VM applies to constructed frames.
        let max_binding_slot = fragment
            .root_callable_bindings
            .iter()
            .map(|binding| binding.local_slot as usize + 1)
            .max()
            .unwrap_or(0);
        let entry_locals = fragment_locals
            .max(fragment.local_count)
            .max(max_binding_slot);
        if entry_locals > MAX_FRAME_LOCAL_COUNT {
            return Err(AppendError::FrameLocalLimit {
                requested: entry_locals,
                limit: MAX_FRAME_LOCAL_COUNT,
            });
        }

        // The fragment's root statement list is the `prototype_id: None`
        // region starting at ip 0 (codegen emits it first).
        let fragment_root_end = fragment
            .function_regions
            .iter()
            .find(|region| region.prototype_id.is_none() && region.start_ip == 0)
            .map(|region| region.end_ip)
            .unwrap_or_else(|| fragment.code.len() as u32);
        let entry_end = fragment_root_end
            .checked_add(delta_code)
            .ok_or(AppendError::ProgramTooLarge("fragment root region end"))?;

        let relocated_code = relocate_fragment_code(
            &fragment,
            delta_code,
            delta_const,
            delta_proto,
            &import_plan.slots,
        )?;
        let relocated_code_len = u32::try_from(relocated_code.len())
            .map_err(|_| AppendError::ProgramTooLarge("fragment code length"))?;

        let mut code = self.code.clone();
        code.extend(relocated_code);
        if code.len() > u32::MAX as usize {
            return Err(AppendError::ProgramTooLarge("merged code length"));
        }

        let mut constants = self.constants.clone();
        constants.extend(fragment.constants.iter().cloned());

        // Host import schemas come from the merge plan: adopted slots keep the
        // parent's identity (upgraded from legacy `None` when the fragment
        // carries the full catalog schema), appended slots carry the fragment's.
        // An all-`None` table stays the empty legacy representation.
        let imports = import_plan.imports;
        let host_import_schemas = import_plan.schemas;

        let mut script_functions = self.script_functions.clone();
        for function in &fragment.script_functions {
            script_functions.push(ScriptFunction {
                entry_ip: function
                    .entry_ip
                    .checked_add(delta_code)
                    .ok_or(AppendError::ProgramTooLarge("script function entry ip"))?,
                end_ip: function
                    .end_ip
                    .checked_add(delta_code)
                    .ok_or(AppendError::ProgramTooLarge("script function end ip"))?,
            });
        }

        let mut callable_prototypes = self.callable_prototypes.clone();
        for prototype in &fragment.callable_prototypes {
            let mut relocated = prototype.clone();
            match relocated.target {
                CallableTarget::ScriptFunction(id) => {
                    if id as usize >= fragment.script_functions.len() {
                        return Err(AppendError::InvalidCallablePrototype(id));
                    }
                    relocated.target =
                        CallableTarget::ScriptFunction(id.checked_add(delta_script).ok_or(
                            AppendError::ProgramTooLarge("script function prototype target"),
                        )?);
                }
                CallableTarget::HostImport(index) => {
                    // Builtin call ids are immutable; host slots are adopted or
                    // appended by import name.
                    relocated.target = CallableTarget::HostImport(relocate_host_call_index(
                        index,
                        &import_plan.slots,
                    )?);
                }
            }
            callable_prototypes.push(relocated);
        }

        // The synthetic zero-arity entry script function and prototype go
        // after every fragment-owned id.
        let entry_script_id = u32::try_from(script_functions.len())
            .map_err(|_| AppendError::ProgramTooLarge("script function count"))?;
        script_functions.push(ScriptFunction {
            entry_ip: delta_code,
            end_ip: entry_end,
        });
        let entry_prototype_id = u32::try_from(callable_prototypes.len())
            .map_err(|_| AppendError::ProgramTooLarge("callable prototype count"))?;
        callable_prototypes.push(CallablePrototype {
            kind: CallableKind::FunctionItem,
            target: CallableTarget::ScriptFunction(entry_script_id),
            arity: 0,
            frame_local_count: entry_locals,
            parameter_slots: Vec::new(),
            capture_source_slots: Vec::new(),
            capture_slots: Vec::new(),
            capture_modes: Vec::new(),
            self_slot: None,
            schema: None,
        });

        let mut function_regions = self.function_regions.clone();
        for region in &fragment.function_regions {
            function_regions.push(FunctionRegion {
                start_ip: region
                    .start_ip
                    .checked_add(delta_code)
                    .ok_or(AppendError::ProgramTooLarge("function region start ip"))?,
                end_ip: region
                    .end_ip
                    .checked_add(delta_code)
                    .ok_or(AppendError::ProgramTooLarge("function region end ip"))?,
                prototype_id: match region.prototype_id {
                    Some(id) => Some(
                        id.checked_add(delta_proto)
                            .ok_or(AppendError::ProgramTooLarge("function region prototype id"))?,
                    ),
                    None => None,
                },
            });
        }

        let mut ret_cleanups = self.ret_cleanups.clone();
        for plan in &fragment.ret_cleanups {
            let mut relocated = plan.clone();
            relocated.site = relocated
                .site
                .checked_add(delta_code)
                .ok_or(AppendError::ProgramTooLarge("cleanup site"))?;
            ret_cleanups.push(relocated);
        }

        let mut named_struct_decls = self.named_struct_decls.clone();
        for (name, decl) in &fragment.named_struct_decls {
            match named_struct_decls.get(name) {
                Some(existing) if existing != decl => {
                    return Err(AppendError::NamedStructConflict(name.as_str().into()));
                }
                Some(_) => {}
                None => {
                    named_struct_decls.insert(name.clone(), decl.clone());
                }
            }
        }

        // Declared-name provenance merges alongside the decl table it
        // describes: after the rename plan above, every fragment provenance
        // key is exactly a fragment decl key (or an adopted parent key), so the
        // provenance ⇔ decl-table invariant holds for a later append.
        let mut guest_type_declared_names = self.guest_type_declared_names.clone();
        for (internal, declared) in &fragment.guest_type_declared_names {
            guest_type_declared_names
                .entry(internal.clone())
                .or_insert_with(|| declared.clone());
        }

        let mut type_map = self.type_map.clone();
        if let Some(fragment_map) = &fragment.type_map {
            let merged = type_map.get_or_insert_with(|| TypeMap {
                strict_types: fragment_map.strict_types,
                ..TypeMap::default()
            });
            for (ip, types) in &fragment_map.operand_types {
                let shifted = (*ip as u64)
                    .checked_add(u64::from(delta_code))
                    .ok_or(AppendError::ProgramTooLarge("operand hint offset"))?;
                merged.operand_types.insert(shifted as usize, *types);
            }
        }

        let debug = fragment.debug.as_ref().map(|info| {
            let mut shifted = info.clone();
            for line in &mut shifted.lines {
                line.offset = line.offset.saturating_add(delta_code);
            }
            shifted
        });

        let entry_bindings = fragment
            .root_callable_bindings
            .iter()
            .map(|binding| {
                Ok(RootCallableBinding {
                    local_slot: binding.local_slot,
                    prototype_id: binding.prototype_id.checked_add(delta_proto).ok_or(
                        AppendError::ProgramTooLarge("root callable binding prototype id"),
                    )?,
                })
            })
            .collect::<Result<Vec<_>, AppendError>>()?;

        let constants_end = u32::try_from(constants.len())
            .map_err(|_| AppendError::ProgramTooLarge("constant count"))?;
        let code_end = delta_code
            .checked_add(relocated_code_len)
            .ok_or(AppendError::ProgramTooLarge("merged code length"))?;
        let mut fragment_entries = parent_entries;
        fragment_entries.push(FragmentEntry {
            prototype_id: entry_prototype_id,
            prototypes: delta_proto..entry_prototype_id,
            constants: delta_const..constants_end,
            code: delta_code..code_end,
            local_count: entry_locals,
            root_callable_bindings: entry_bindings,
            debug,
            label: label.map(Into::into),
        });

        let program = Program {
            constants,
            code,
            local_count: self.local_count,
            imports,
            host_import_schemas,
            named_struct_decls,
            guest_type_declared_names,
            debug: self.debug.clone(),
            type_map,
            script_functions,
            callable_prototypes,
            function_regions,
            root_callable_bindings: self.root_callable_bindings.clone(),
            exported_callables: self.exported_callables.clone(),
            ret_cleanups,
            fragment_entries,
            decoded_instruction_data_cache: Arc::new(OnceLock::new()),
            operand_type_hints_cache: Arc::new(OnceLock::new()),
        };
        let entry = program
            .fragment_entries
            .last()
            .cloned()
            .expect("fragment entry pushed above");
        Ok(AppendedProgram { program, entry })
    }

    #[allow(dead_code)]
    pub(crate) fn shared_decoded_instruction_data(&self) -> Arc<DecodedInstructionData> {
        Arc::clone(
            self.decoded_instruction_data_cache
                .get_or_init(|| Arc::new(DecodedInstructionData::build(self))),
        )
    }

    #[allow(dead_code)]
    pub(crate) fn shared_operand_type_hints(&self) -> Option<Arc<[u8]>> {
        self.operand_type_hints_cache
            .get_or_init(|| build_operand_type_hints(self.code.len(), self.type_map.as_ref()))
            .clone()
    }
}

/// Marker prefix distinguishing a declared-name-normalized schema leaf from any
/// internal type name, so normalization can never conflate the two.
const DECLARED_NAME_MARKER: char = '\u{1}';

/// Deterministic name minted for a re-keyed appended guest type.
///
/// The compiler's only guest minting family is
/// `__guest_type_m{module}_s{index}` (compile-local rank), so this family is
/// un-mintable by any later compile *and* unknown to every host catalog. Host
/// lookup wins on name collisions, so a fresh name must never be a catalog
/// name.
fn appended_guest_type_name(entry_ordinal: usize, ordinal: usize) -> String {
    format!("__guest_type_append_e{entry_ordinal}_s{ordinal}")
}

/// One append's guest-type merge plan.
struct GuestTypeRenamePlan {
    /// Fragment internal name -> merged internal name (parent key or fresh).
    renames: HashMap<String, String>,
    /// Unified target -> the parent declaration the merge keeps verbatim.
    adopted: HashMap<String, StructDecl>,
}

/// Fails closed when declared-name provenance and the guest decl table
/// disagree. An orphaned entry is a compiler bug, never a silent fallback.
fn check_guest_type_provenance(program: &Program) -> Result<(), AppendError> {
    for internal in program.guest_type_declared_names.keys() {
        if !program.named_struct_decls.contains_key(internal) {
            return Err(AppendError::NamedStructProvenance(internal.clone().into()));
        }
    }
    Ok(())
}

/// Internal name -> normalized declared-name leaf for `remap_type_schema_names`.
fn declared_name_spellings(declared: &HashMap<String, String>) -> HashMap<String, String> {
    declared
        .iter()
        .map(|(internal, name)| {
            (
                internal.clone(),
                format!("{DECLARED_NAME_MARKER}decl:{name}"),
            )
        })
        .collect()
}

/// Rewrites every nested `TypeSchema::Named` internal name to its declared
/// spelling, producing a schema that is comparable across compiles.
///
/// `TypeSchema` is a finite tree: guest recursion lives in the name graph, so a
/// `Named` leaf is never expanded and no cycle machinery is needed.
fn declared_name_normalized_schema(
    schema: &TypeSchema,
    spellings: &HashMap<String, String>,
) -> TypeSchema {
    let mut normalized = schema.clone();
    crate::compiler::linker::remap_type_schema_names(&mut normalized, spellings);
    normalized
}

/// Two declarations denote the same type iff they share the declared name
/// (checked by the caller), type parameters, origin, and declared-name-
/// normalized body.
fn same_declared_type(
    lhs: &StructDecl,
    lhs_spellings: &HashMap<String, String>,
    rhs: &StructDecl,
    rhs_spellings: &HashMap<String, String>,
) -> bool {
    lhs.type_params == rhs.type_params
        && lhs.origin == rhs.origin
        && declared_name_normalized_schema(&lhs.body_schema, lhs_spellings)
            == declared_name_normalized_schema(&rhs.body_schema, rhs_spellings)
}

/// Plans the fragment-side renames that make the fragment's guest type
/// declarations merge by identity instead of by compile-local rank.
///
/// Rules (fail-closed):
/// - a fragment decl with no declared-name provenance keeps the legacy key-only
///   rule (the caller's merge decides);
/// - same declared name + equal `(type_params, origin, normalized body)` as a
///   parent decl ⇒ unify onto the parent key (`min` candidate, deterministic).
///   Another same-named parent decl with a *different* body is a legitimately
///   distinct type from another module: untouched;
/// - same declared name but no equal parent candidate ⇒
///   [`AppendError::NamedStructConflict`], naming the declared type;
/// - different declared name ⇒ never unified. A parent key collision is a rank
///   artefact and carries no identity, so the fragment decl is re-keyed to an
///   un-mintable fresh name.
fn plan_guest_type_renames(
    parent: &Program,
    fragment: &Program,
    entry_ordinal: usize,
) -> Result<GuestTypeRenamePlan, AppendError> {
    let mut plan = GuestTypeRenamePlan {
        renames: HashMap::new(),
        adopted: HashMap::new(),
    };
    // F2 applies to the parent regardless of the fragment: an orphaned
    // provenance entry is a compiler bug, never a silent fallback.
    check_guest_type_provenance(parent)?;
    // F5: no fragment provenance means no declared identity to key on.
    if fragment.guest_type_declared_names.is_empty() {
        return Ok(plan);
    }
    check_guest_type_provenance(fragment)?;

    let parent_spellings = declared_name_spellings(&parent.guest_type_declared_names);
    let fragment_spellings = declared_name_spellings(&fragment.guest_type_declared_names);

    // Parent candidates per declared name, in deterministic (sorted) order.
    let mut sorted_parent = parent
        .guest_type_declared_names
        .iter()
        .collect::<Vec<(&String, &String)>>();
    sorted_parent.sort_by(|(lhs, _), (rhs, _)| lhs.cmp(rhs));
    let mut candidates: HashMap<&str, Vec<&str>> = HashMap::new();
    for (internal, declared) in sorted_parent {
        candidates
            .entry(declared.as_str())
            .or_default()
            .push(internal.as_str());
    }

    let mut sorted_fragment = fragment
        .guest_type_declared_names
        .iter()
        .collect::<Vec<(&String, &String)>>();
    sorted_fragment.sort_by(|(lhs, _), (rhs, _)| lhs.cmp(rhs));

    let mut normalized = HashMap::<&str, TypeSchema>::new();
    let mut rekey = Vec::<&String>::new();
    for (internal, declared) in sorted_fragment {
        let fragment_decl = &fragment.named_struct_decls[internal];
        let fragment_normalized =
            declared_name_normalized_schema(&fragment_decl.body_schema, &fragment_spellings);
        if let Some(parent_candidates) = candidates.get(declared.as_str()) {
            let mut target: Option<&str> = None;
            for candidate in parent_candidates {
                let parent_decl = &parent.named_struct_decls[*candidate];
                if same_declared_type(
                    parent_decl,
                    &parent_spellings,
                    fragment_decl,
                    &fragment_spellings,
                ) {
                    target = Some(match target {
                        Some(previous) if previous < *candidate => previous,
                        _ => *candidate,
                    });
                }
            }
            let Some(target) = target else {
                return Err(AppendError::NamedStructConflict(declared.clone().into()));
            };
            plan.renames.insert(internal.clone(), target.to_string());
            plan.adopted.insert(
                target.to_string(),
                parent.named_struct_decls[target].clone(),
            );
            normalized.insert(internal.as_str(), fragment_normalized);
            continue;
        }
        if parent.named_struct_decls.contains_key(internal) {
            rekey.push(internal);
        }
        normalized.insert(internal.as_str(), fragment_normalized);
    }

    if !rekey.is_empty() {
        rekey.sort();
        let mut ordinal = 0usize;
        for internal in rekey {
            loop {
                let fresh = appended_guest_type_name(entry_ordinal, ordinal);
                ordinal = ordinal
                    .checked_add(1)
                    .ok_or(AppendError::ProgramTooLarge("appended guest type names"))?;
                if parent.named_struct_decls.contains_key(&fresh)
                    || fragment.named_struct_decls.contains_key(&fresh)
                    || plan.renames.values().any(|target| *target == fresh)
                {
                    continue;
                }
                plan.renames.insert(internal.clone(), fresh);
                break;
            }
        }
    }

    // F3: two fragment decls may share a target only when they are the same
    // declared type with a normalized-equal body.
    let mut seen_targets = HashMap::<&str, &str>::new();
    let sorted_renames = {
        let mut entries = plan.renames.iter().collect::<Vec<(&String, &String)>>();
        entries.sort_by(|(lhs, _), (rhs, _)| lhs.cmp(rhs));
        entries
    };
    for (source, target) in sorted_renames {
        if let Some(previous) = seen_targets.insert(target.as_str(), source.as_str())
            && (fragment.guest_type_declared_names.get(previous)
                != fragment.guest_type_declared_names.get(source)
                || normalized[previous] != normalized[source.as_str()])
        {
            let declared = fragment
                .guest_type_declared_names
                .get(source)
                .cloned()
                .unwrap_or_else(|| source.clone());
            return Err(AppendError::NamedStructConflict(declared.into()));
        }
    }

    Ok(plan)
}

/// Applies the planned renames to the owned fragment before any relocation
/// reads a schema. Rewrites decl keys and `StructDecl.name`, decl bodies,
/// prototype schemas, `RetCleanupLocal` schemas, `TypeMap.local_schemas`, and
/// rekeys the fragment's declared-name provenance so the
/// provenance ⇔ decl-table invariant survives a second append.
fn apply_guest_type_renames(fragment: &mut Program, plan: &GuestTypeRenamePlan) {
    if plan.renames.is_empty() {
        return;
    }
    let renames = &plan.renames;
    let mut decls = HashMap::with_capacity(fragment.named_struct_decls.len());
    for (internal, mut decl) in std::mem::take(&mut fragment.named_struct_decls) {
        let target = renames.get(&internal).cloned().unwrap_or(internal);
        if let Some(adopted) = plan.adopted.get(&target) {
            // A unified declaration keeps the parent's verbatim declaration:
            // it is the same type by declared identity, and the parent body
            // already uses parent names (the rename map must not touch it).
            decls.insert(target, adopted.clone());
            continue;
        }
        decl.name = target.clone();
        crate::compiler::linker::remap_type_schema_names(&mut decl.body_schema, renames);
        decls.insert(target, decl);
    }
    fragment.named_struct_decls = decls;

    for prototype in &mut fragment.callable_prototypes {
        if let Some(schema) = prototype.schema.as_mut() {
            crate::compiler::linker::remap_type_schema_names(schema, renames);
        }
    }
    for cleanup in &mut fragment.ret_cleanups {
        for local in &mut cleanup.locals {
            crate::compiler::linker::remap_type_schema_names(&mut local.schema, renames);
        }
    }
    if let Some(map) = fragment.type_map.as_mut() {
        for schema in map.local_schemas.iter_mut().flatten() {
            crate::compiler::linker::remap_type_schema_names(schema, renames);
        }
    }

    let mut declared_names = HashMap::with_capacity(fragment.guest_type_declared_names.len());
    for (internal, declared) in std::mem::take(&mut fragment.guest_type_declared_names) {
        let target = renames.get(&internal).cloned().unwrap_or(internal);
        declared_names.entry(target).or_insert(declared);
    }
    fragment.guest_type_declared_names = declared_names;
}

/// One append's host-import merge.
struct FragmentImportPlan {
    /// Fragment-local import index -> merged import slot.
    slots: Vec<u16>,
    /// The merged import table. The parent prefix is unchanged.
    imports: Vec<HostImport>,
    /// Schemas aligned with `imports`; empty keeps the legacy name/arity-only
    /// representation.
    schemas: Vec<Option<HostImportSchema>>,
}

/// True when a fragment import is compatible with an existing merged slot
/// under schema-aware adoption rules.
///
/// The reuse key is the import's structural identity, not the name alone: a
/// same-named import with a different arity, return type or parameter
/// value-type/passing shape is a distinct binding (overload) and is never
/// compatible. The catalog-wide fingerprint is deliberately excluded — it
/// identifies the whole catalog, so a fragment compiled against an
/// eval-extended catalog would otherwise carry an unmatchable fingerprint for
/// an unchanged import and append a duplicate slot. A missing side is
/// compatible with a typed one — a legacy fragment import may reuse a typed
/// parent slot, and a fragment schema may upgrade a legacy parent slot.
///
/// Compatibility alone is not adoption: the caller counts compatible
/// candidates and adopts only when there is exactly one. A missing side
/// against several typed candidates is ambiguous and must fail closed instead
/// of picking the first slot.
fn adoptable_import(
    existing: &HostImport,
    existing_schema: Option<&HostImportSchema>,
    import: &HostImport,
    schema: Option<&HostImportSchema>,
) -> bool {
    existing.name == import.name
        && existing.arity == import.arity
        && existing.return_type == import.return_type
        && match (existing_schema, schema) {
            (Some(existing), Some(incoming)) => existing.structurally_eq(incoming),
            _ => true,
        }
}

/// Plans the merged import table for one append.
///
/// Every fragment import whose identity matches exactly one already-merged
/// import adopts that slot, so the merged table does not grow by duplicates.
/// Only genuinely new identities are appended after the parent prefix, and
/// their slots stay below the builtin call-index range. A fragment import that
/// is compatible with more than one merged slot (for example a schema-less
/// fragment import against two typed overloads of the same name and arity)
/// fails closed with [`AppendError::AmbiguousHostImport`]: the merge never
/// guesses which overload the fragment's call means.
fn plan_fragment_imports(
    parent: &Program,
    fragment: &Program,
) -> Result<FragmentImportPlan, AppendError> {
    let parent_schemas = if parent.host_import_schemas.is_empty() {
        vec![None; parent.imports.len()]
    } else {
        parent.host_import_schemas.clone()
    };
    let fragment_schemas = if fragment.host_import_schemas.is_empty() {
        vec![None; fragment.imports.len()]
    } else {
        fragment.host_import_schemas.clone()
    };

    // Name/arity/return-type -> merged slots, so adoption is a bounded lookup
    // even for large import tables. A name with several catalog overloads
    // records several slots and each candidate is matched on full identity.
    type ImportKey = (String, u8, ValueType);
    let mut identity_slots: HashMap<ImportKey, Vec<u16>> = HashMap::new();
    for (slot, import) in parent.imports.iter().enumerate() {
        identity_slots
            .entry((import.name.clone(), import.arity, import.return_type))
            .or_default()
            .push(slot as u16);
    }

    // Collect every compatible candidate so adoption is decided by the whole
    // candidate set, never by first match.
    let mut imports = parent.imports.clone();
    let mut schemas = parent_schemas;
    let mut slots = Vec::with_capacity(fragment.imports.len());
    for (index, import) in fragment.imports.iter().enumerate() {
        let fragment_schema = fragment_schemas.get(index).cloned().flatten();
        let key = (import.name.clone(), import.arity, import.return_type);
        let compatible: Vec<u16> = identity_slots
            .get(&key)
            .map(|candidates| {
                candidates
                    .iter()
                    .copied()
                    .filter(|slot| {
                        adoptable_import(
                            &imports[*slot as usize],
                            schemas[*slot as usize].as_ref(),
                            import,
                            fragment_schema.as_ref(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let adopted = match compatible.as_slice() {
            [] => None,
            [slot] => Some(*slot),
            // A missing schema side is compatible with every typed candidate,
            // so adopting the first would silently relocate this fragment's
            // call onto an arbitrary overload. Fail closed instead.
            candidates => {
                return Err(AppendError::AmbiguousHostImport {
                    name: import.name.clone().into_boxed_str(),
                    candidates: candidates.len(),
                });
            }
        };
        let slot = match adopted {
            Some(slot) => {
                // A legacy parent identity is upgraded by the fragment's full
                // catalog schema for the same import.
                if schemas[slot as usize].is_none() && fragment_schema.is_some() {
                    schemas[slot as usize] = fragment_schema;
                }
                slot
            }
            None => {
                let slot = u16::try_from(imports.len())
                    .map_err(|_| AppendError::ProgramTooLarge("host import count"))?;
                imports.push(import.clone());
                schemas.push(fragment_schema);
                identity_slots.entry(key).or_default().push(slot);
                slot
            }
        };
        if slot >= FIRST_BUILTIN_CALL_INDEX {
            return Err(AppendError::IndexOverflow {
                what: "host import slot",
                index: u64::from(slot),
            });
        }
        slots.push(slot);
    }

    if schemas.iter().all(Option::is_none) {
        // Preserve legacy "no schema table" representation exactly.
        schemas.clear();
    }
    Ok(FragmentImportPlan {
        slots,
        imports,
        schemas,
    })
}

/// Rebases one fragment host call site onto its merged import slot.
///
/// Builtin ids live in `0xFF8C..=0xFFFF` and are immutable; host slots are
/// adopted or appended by name, so every in-range operand must name an index
/// the fragment itself declares. A mapping onto the builtin range is rejected
/// rather than silently reinterpreting the call.
fn relocate_host_call_index(index: u16, import_slots: &[u16]) -> Result<u16, AppendError> {
    if index >= FIRST_BUILTIN_CALL_INDEX {
        return Ok(index);
    }
    let slot = import_slots
        .get(usize::from(index))
        .copied()
        .ok_or(AppendError::InvalidHostImport(usize::from(index)))?;
    if slot >= FIRST_BUILTIN_CALL_INDEX {
        return Err(AppendError::IndexOverflow {
            what: "host import call index",
            index: u64::from(slot),
        });
    }
    Ok(slot)
}

fn relocate_fragment_code(
    fragment: &Program,
    delta_code: u32,
    delta_const: u32,
    delta_proto: u32,
    import_slots: &[u16],
) -> Result<Vec<u8>, AppendError> {
    let code = &fragment.code;

    // Jump targets in the fragment are absolute fragment-local ips, so a
    // valid target must both stay inside this code and land on an instruction
    // boundary this walker can produce.
    let mut starts = vec![false; code.len()];
    let mut ip = 0usize;
    while ip < code.len() {
        starts[ip] = true;
        let opcode =
            OpCode::try_from(code[ip]).map_err(|_| AppendError::InvalidOpcode(code[ip]))?;
        let next = ip
            .checked_add(1 + opcode.operand_len())
            .ok_or(AppendError::TruncatedCode)?;
        if next > code.len() {
            return Err(AppendError::TruncatedCode);
        }
        ip = next;
    }

    let mut out = Vec::with_capacity(code.len());
    let mut ip = 0usize;
    while ip < code.len() {
        let opcode =
            OpCode::try_from(code[ip]).map_err(|_| AppendError::InvalidOpcode(code[ip]))?;
        let operand_len = opcode.operand_len();
        let operands = &code[ip + 1..ip + 1 + operand_len];
        out.push(code[ip]);
        match opcode {
            OpCode::Ldc => {
                let index = u32::from_le_bytes(operands.try_into().expect("ldc operand"));
                let shifted = u64::from(index) + u64::from(delta_const);
                if shifted > u64::from(u32::MAX) {
                    return Err(AppendError::IndexOverflow {
                        what: "constant",
                        index: shifted,
                    });
                }
                out.extend_from_slice(&(shifted as u32).to_le_bytes());
            }
            OpCode::Br | OpCode::Brfalse => {
                let target = u32::from_le_bytes(operands[..4].try_into().expect("branch target"));
                if target as usize >= code.len() || !starts[target as usize] {
                    return Err(AppendError::InvalidJumpTarget { target });
                }
                let shifted = u64::from(target) + u64::from(delta_code);
                if shifted > u64::from(u32::MAX) {
                    return Err(AppendError::IndexOverflow {
                        what: "branch target",
                        index: shifted,
                    });
                }
                out.extend_from_slice(&(shifted as u32).to_le_bytes());
            }
            OpCode::Call => {
                let index = u16::from_le_bytes(operands[..2].try_into().expect("call index"));
                let relocated = relocate_host_call_index(index, import_slots)?;
                out.extend_from_slice(&relocated.to_le_bytes());
                out.push(operands[2]);
            }
            OpCode::CallScript => {
                let prototype_id =
                    u32::from_le_bytes(operands[..4].try_into().expect("callscript prototype"));
                if prototype_id as usize >= fragment.callable_prototypes.len() {
                    return Err(AppendError::InvalidCallablePrototype(prototype_id));
                }
                let shifted = u64::from(prototype_id) + u64::from(delta_proto);
                if shifted > u64::from(u32::MAX) {
                    return Err(AppendError::IndexOverflow {
                        what: "script prototype",
                        index: shifted,
                    });
                }
                out.extend_from_slice(&(shifted as u32).to_le_bytes());
                out.push(operands[4]);
            }
            _ => out.extend_from_slice(operands),
        }
        ip += 1 + operand_len;
    }
    Ok(out)
}

#[allow(dead_code)]
fn build_operand_type_hints(code_len: usize, type_map: Option<&TypeMap>) -> Option<Arc<[u8]>> {
    let type_map = type_map?;
    if type_map.operand_types.is_empty() {
        return None;
    }

    let mut hints = vec![0u8; code_len];
    for (offset, (lhs, rhs)) in &type_map.operand_types {
        let Some(entry) = hints.get_mut(*offset) else {
            continue;
        };
        *entry = (*lhs as u8) | ((*rhs as u8) << 4);
    }
    Some(Arc::from(hints.into_boxed_slice()))
}

#[allow(dead_code)]
fn read_u32_at(code: &[u8], offset: usize) -> Option<u32> {
    let bytes = code.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn infer_local_count_from_code(code: &[u8]) -> usize {
    let mut ip = 0usize;
    let mut max_local_index: Option<u8> = None;

    while let Some(&opcode) = code.get(ip) {
        ip += 1;
        let Ok(opcode) = OpCode::try_from(opcode) else {
            break;
        };
        let operand_len = opcode.operand_len();
        if ip + operand_len > code.len() {
            break;
        }
        match opcode {
            OpCode::Ldloc | OpCode::Stloc => {
                let index = code[ip];
                max_local_index = Some(max_local_index.map_or(index, |prev| prev.max(index)));
            }
            _ => {}
        }
        ip += operand_len;
    }

    max_local_index.map_or(0, |index| index as usize + 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OpCode {
    Nop = 0x00,
    Ret = 0x01,
    Ldc = 0x02,
    Add = 0x03,
    Sub = 0x04,
    Mul = 0x05,
    Div = 0x06,
    Neg = 0x07,
    Ceq = 0x08,
    Clt = 0x09,
    Cgt = 0x0A,
    Br = 0x0B,
    Brfalse = 0x0C,
    Pop = 0x0D,
    Dup = 0x0E,
    Ldloc = 0x0F,
    Stloc = 0x10,
    /// Static builtin/host call. Operands: `import:u16` little-endian then
    /// `argc:u8` (3 operand bytes). The `u16` operand is an explicit static
    /// builtin call index from the catalog (or a host-import slot), never a
    /// count-derived offset. Consumes `argc` arguments from the stack; the
    /// callee is owned by the builtin catalog, so no callable value exists
    /// in the frame.
    Call = 0x11,
    Shl = 0x12,
    Shr = 0x13,
    Mod = 0x14,
    And = 0x15,
    Or = 0x16,
    Not = 0x17,
    Lshr = 0x18,
    /// Dynamic callable-value call. Operand: `argc:u8` (1 operand byte).
    /// Consumes a stack segment in `callee, arg0, ..., argN` order: the
    /// callable value (including its environment, if any) is owned by the
    /// caller operand stack at the call site and remains the caller's
    /// responsibility.
    CallValue = 0x19,
    /// Static script-function call by prototype id. Operands: `prototype_id:
    /// u32` little-endian then `argc: u8` (5 operand bytes). The callee is
    /// resolved through callable prototype metadata; no callable value is
    /// consumed from the stack, so environment-free named functions can be
    /// called without a hidden callable local.
    CallScript = 0x1A,
}

impl TryFrom<u8> for OpCode {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            x if x == Self::Nop as u8 => Ok(Self::Nop),
            x if x == Self::Ret as u8 => Ok(Self::Ret),
            x if x == Self::Ldc as u8 => Ok(Self::Ldc),
            x if x == Self::Add as u8 => Ok(Self::Add),
            x if x == Self::Sub as u8 => Ok(Self::Sub),
            x if x == Self::Mul as u8 => Ok(Self::Mul),
            x if x == Self::Div as u8 => Ok(Self::Div),
            x if x == Self::Neg as u8 => Ok(Self::Neg),
            x if x == Self::Ceq as u8 => Ok(Self::Ceq),
            x if x == Self::Clt as u8 => Ok(Self::Clt),
            x if x == Self::Cgt as u8 => Ok(Self::Cgt),
            x if x == Self::Br as u8 => Ok(Self::Br),
            x if x == Self::Brfalse as u8 => Ok(Self::Brfalse),
            x if x == Self::Pop as u8 => Ok(Self::Pop),
            x if x == Self::Dup as u8 => Ok(Self::Dup),
            x if x == Self::Ldloc as u8 => Ok(Self::Ldloc),
            x if x == Self::Stloc as u8 => Ok(Self::Stloc),
            x if x == Self::Call as u8 => Ok(Self::Call),
            x if x == Self::Shl as u8 => Ok(Self::Shl),
            x if x == Self::Shr as u8 => Ok(Self::Shr),
            x if x == Self::Mod as u8 => Ok(Self::Mod),
            x if x == Self::And as u8 => Ok(Self::And),
            x if x == Self::Or as u8 => Ok(Self::Or),
            x if x == Self::Not as u8 => Ok(Self::Not),
            x if x == Self::Lshr as u8 => Ok(Self::Lshr),
            x if x == Self::CallValue as u8 => Ok(Self::CallValue),
            x if x == Self::CallScript as u8 => Ok(Self::CallScript),
            _ => Err(()),
        }
    }
}

impl OpCode {
    pub const fn operand_len(self) -> usize {
        match self {
            Self::Nop
            | Self::Ret
            | Self::Add
            | Self::Sub
            | Self::Mul
            | Self::Div
            | Self::Neg
            | Self::Ceq
            | Self::Clt
            | Self::Cgt
            | Self::Pop
            | Self::Dup
            | Self::Shl
            | Self::Shr
            | Self::Mod
            | Self::And
            | Self::Or
            | Self::Not
            | Self::Lshr => 0,
            Self::Ldc | Self::Br | Self::Brfalse => 4,
            Self::Ldloc | Self::Stloc | Self::CallValue => 1,
            Self::Call => 3,
            Self::CallScript => 5,
        }
    }

    pub fn mnemonic(self) -> &'static str {
        match self {
            OpCode::Nop => "nop",
            OpCode::Ret => "ret",
            OpCode::Ldc => "ldc",
            OpCode::Add => "add",
            OpCode::Sub => "sub",
            OpCode::Mul => "mul",
            OpCode::Div => "div",
            OpCode::Neg => "neg",
            OpCode::Ceq => "ceq",
            OpCode::Clt => "clt",
            OpCode::Cgt => "cgt",
            OpCode::Br => "br",
            OpCode::Brfalse => "brfalse",
            OpCode::Pop => "pop",
            OpCode::Dup => "dup",
            OpCode::Ldloc => "ldloc",
            OpCode::Stloc => "stloc",
            OpCode::Call => "call",
            OpCode::Shl => "shl",
            OpCode::Shr => "shr",
            OpCode::Mod => "mod",
            OpCode::And => "and",
            OpCode::Or => "or",
            OpCode::Not => "not",
            OpCode::Lshr => "lshr",
            Self::CallValue => "callvalue",
            Self::CallScript => "callscript",
        }
    }

    pub fn parse_mnemonic(op: &str) -> Option<Self> {
        match op {
            "nop" => Some(OpCode::Nop),
            "ret" => Some(OpCode::Ret),
            "ldc" => Some(OpCode::Ldc),
            "add" => Some(OpCode::Add),
            "sub" => Some(OpCode::Sub),
            "mul" => Some(OpCode::Mul),
            "div" => Some(OpCode::Div),
            "neg" => Some(OpCode::Neg),
            "ceq" => Some(OpCode::Ceq),
            "clt" => Some(OpCode::Clt),
            "cgt" => Some(OpCode::Cgt),
            "br" => Some(OpCode::Br),
            "brfalse" => Some(OpCode::Brfalse),
            "pop" => Some(OpCode::Pop),
            "dup" => Some(OpCode::Dup),
            "ldloc" => Some(OpCode::Ldloc),
            "stloc" => Some(OpCode::Stloc),
            "call" => Some(OpCode::Call),
            "shl" => Some(OpCode::Shl),
            "shr" => Some(OpCode::Shr),
            "mod" => Some(OpCode::Mod),
            "and" => Some(OpCode::And),
            "or" => Some(OpCode::Or),
            "not" => Some(OpCode::Not),
            "lshr" => Some(OpCode::Lshr),
            "callvalue" => Some(OpCode::CallValue),
            "callscript" => Some(OpCode::CallScript),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_value_clone_shares_backing() {
        let string = Value::string("hello");
        let string_clone = string.clone();
        let (Value::String(lhs), Value::String(rhs)) = (&string, &string_clone) else {
            panic!("expected string values");
        };
        assert!(Arc::ptr_eq(lhs, rhs));

        let array = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let array_clone = array.clone();
        let (Value::Array(lhs), Value::Array(rhs)) = (&array, &array_clone) else {
            panic!("expected array values");
        };
        assert!(Arc::ptr_eq(lhs, rhs));

        let bytes = Value::bytes([1u8, 2, 3]);
        let bytes_clone = bytes.clone();
        let (Value::Bytes(lhs), Value::Bytes(rhs)) = (&bytes, &bytes_clone) else {
            panic!("expected bytes values");
        };
        assert!(Arc::ptr_eq(lhs, rhs));

        let map = Value::map(vec![(Value::string("k"), Value::Int(9))]);
        let map_clone = map.clone();
        let (Value::Map(lhs), Value::Map(rhs)) = (&map, &map_clone) else {
            panic!("expected map values");
        };
        assert!(Arc::ptr_eq(lhs, rhs));
    }

    #[test]
    fn bytes_map_key_uses_value_lookup() {
        let key = Value::bytes([0x01u8, 0x02, 0x03]);
        let expected = Value::Bool(true);

        let mut map = VmMap::new();
        map.insert(key, expected.clone());

        assert_eq!(
            map.get(&Value::bytes([0x01u8, 0x02, 0x03])),
            Some(&expected)
        );
        assert_eq!(map.get(&Value::bytes([0x01u8, 0x02, 0x04])), None);
    }

    #[test]
    fn composite_map_key_remains_stable_after_alias_detach() {
        let source_key = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let alias = source_key.clone();
        let lookup_key = source_key.clone();
        let expected = Value::string("kept");

        let mut map = VmMap::new();
        map.insert(source_key, expected.clone());

        let mutated_alias = match alias {
            Value::Array(values) => {
                let mut owned = unwrap_or_clone_shared(values);
                owned[0] = Value::Int(9);
                Value::array(owned)
            }
            other => panic!("expected array alias, got {other:?}"),
        };

        assert_eq!(map.get(&lookup_key), Some(&expected));
        assert_eq!(
            map.get(&Value::array(vec![Value::Int(1), Value::Int(2)])),
            None
        );
        assert_eq!(map.get(&mutated_alias), None);
    }

    #[test]
    fn nested_map_keys_use_identity_lookup() {
        let nested_key = Value::map(vec![
            (Value::string("a"), Value::Int(1)),
            (Value::string("b"), Value::Int(2)),
        ]);
        let lookup_key = nested_key.clone();
        let structural_peer = Value::map(vec![
            (Value::string("b"), Value::Int(2)),
            (Value::string("a"), Value::Int(1)),
        ]);
        let expected = Value::Bool(true);

        let mut map = VmMap::new();
        map.insert(nested_key, expected.clone());

        assert_eq!(map.get(&lookup_key), Some(&expected));
        assert_eq!(map.get(&structural_peer), None);
    }

    #[test]
    fn vm_map_cached_len_stays_in_sync() {
        let mut map = VmMap::new();
        assert_eq!(map.len(), 0);

        assert_eq!(map.insert(Value::string("a"), Value::Int(1)), None);
        assert_eq!(map.len(), 1);

        assert_eq!(
            map.insert(Value::string("a"), Value::Int(2)),
            Some(Value::Int(1))
        );
        assert_eq!(map.len(), 1);

        assert_eq!(map.insert(Value::string("b"), Value::Int(3)), None);
        assert_eq!(map.len(), 2);

        assert_eq!(map.remove(&Value::string("missing")), None);
        assert_eq!(map.len(), 2);

        assert_eq!(map.remove(&Value::string("a")), Some(Value::Int(2)));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn call_script_opcode_contract() {
        // ISA contract: CallScript = 0x1A (immediately after CallValue),
        // operands prototype_id:u32 LE + argc:u8, 5 operand bytes total.
        assert_eq!(OpCode::CallScript as u8, 0x1A);
        assert_eq!(OpCode::CallScript as u8, OpCode::CallValue as u8 + 1);
        assert_eq!(OpCode::CallScript.operand_len(), 5);
        assert_eq!(OpCode::CallScript.mnemonic(), "callscript");
        assert_eq!(
            OpCode::parse_mnemonic("callscript"),
            Some(OpCode::CallScript)
        );
        assert_eq!(OpCode::try_from(0x1A), Ok(OpCode::CallScript));
        assert_eq!(OpCode::CallScript as u8, 0x1A);
    }
}
