use core::cell::RefCell;

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::{
    CallableEnvironment, CallableTarget, CallableValue, HostBinding, HostDispatcher, HostFunction,
    MAX_FRAME_LOCAL_COUNT, OpCode, Program, Value, VmError, resolve_host_functions,
};

pub type VmResult<T> = Result<T, VmError>;
pub const DEFAULT_MAX_SCRIPT_CALL_DEPTH: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmStatus {
    Halted,
}

#[derive(Clone, Copy)]
enum NumericValue {
    Int(i64),
    Float(f64),
}

#[derive(Clone, Debug)]
struct ExecutionFrame {
    return_ip: usize,
    operand_stack_base: usize,
    local_base: usize,
    local_count: usize,
    prototype_id: u32,
}

pub struct Vm<C = ()> {
    program: Program,
    ip: usize,
    stack: Vec<Value>,
    locals: Vec<Value>,
    capture_cells: BTreeMap<usize, Rc<RefCell<Value>>>,
    host_functions: Vec<HostFunction<C>>,
    host_dispatcher: Option<HostDispatcher<C>>,
    context: C,
    fuel: Option<u64>,
    max_script_call_depth: usize,
    frames: Vec<ExecutionFrame>,
    frame_allocation_error: Option<(usize, usize)>,
}

fn find_frame_allocation_error(program: &Program) -> Option<(usize, usize)> {
    if program.local_count() > MAX_FRAME_LOCAL_COUNT {
        return Some((program.local_count(), MAX_FRAME_LOCAL_COUNT));
    }
    program
        .callable_prototypes()
        .iter()
        .find(|prototype| prototype.frame_local_count > MAX_FRAME_LOCAL_COUNT)
        .map(|prototype| (prototype.frame_local_count, MAX_FRAME_LOCAL_COUNT))
}

fn validate_frame_allocation_limits(program: &Program) -> VmResult<()> {
    if let Some((requested, limit)) = find_frame_allocation_error(program) {
        return Err(VmError::FrameAllocationLimit { requested, limit });
    }
    Ok(())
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

impl Vm<()> {
    pub fn new(program: Program) -> Self {
        Self::from_parts(program, (), Vec::new(), None)
    }

    pub fn try_new(program: Program) -> VmResult<Self> {
        validate_frame_allocation_limits(&program)?;
        Ok(Self::new(program))
    }
}

impl<C> Vm<C> {
    pub fn with_host_bindings(
        program: Program,
        context: C,
        bindings: &[HostBinding<C>],
    ) -> VmResult<Self> {
        validate_frame_allocation_limits(&program)?;
        let host_functions = resolve_host_functions(&program, bindings)?;
        Ok(Self::from_parts(program, context, host_functions, None))
    }

    pub fn with_host_dispatcher(
        program: Program,
        context: C,
        dispatcher: HostDispatcher<C>,
    ) -> Self {
        Self::from_parts(program, context, Vec::new(), Some(dispatcher))
    }

    fn from_parts(
        program: Program,
        context: C,
        host_functions: Vec<HostFunction<C>>,
        host_dispatcher: Option<HostDispatcher<C>>,
    ) -> Self {
        let frame_allocation_error = find_frame_allocation_error(&program);
        let local_count = if frame_allocation_error.is_none() {
            program.local_count()
        } else {
            0
        };
        let mut vm = Self {
            program,
            ip: 0,
            stack: Vec::new(),
            locals: vec![Value::Null; local_count],
            capture_cells: BTreeMap::new(),
            host_functions,
            host_dispatcher,
            context,
            fuel: None,
            max_script_call_depth: DEFAULT_MAX_SCRIPT_CALL_DEPTH,
            frames: Vec::new(),
            frame_allocation_error,
        };
        vm.initialize_root_callables();
        vm
    }

    fn initialize_root_callables(&mut self) {
        for binding in self.program.root_callable_bindings() {
            let Some(prototype) = self
                .program
                .callable_prototypes()
                .get(binding.prototype_id as usize)
            else {
                continue;
            };
            let slot = binding.local_slot as usize;
            if let Some(local) = self.locals.get_mut(slot) {
                *local = Value::Callable(Rc::new(CallableValue {
                    prototype_id: binding.prototype_id,
                    kind: prototype.kind,
                    env: None,
                }));
            }
        }
    }

    fn active_local_base(&self) -> usize {
        self.frames.last().map_or(0, |frame| frame.local_base)
    }

    fn absolute_local(&self, index: u8) -> VmResult<usize> {
        let absolute = self
            .active_local_base()
            .checked_add(index as usize)
            .ok_or(VmError::InvalidLocal(index))?;
        (absolute < self.locals.len())
            .then_some(absolute)
            .ok_or(VmError::InvalidLocal(index))
    }

    fn bind_callable_value(&mut self, prototype_id: u32, captures: Vec<Value>) -> VmResult<Value> {
        let prototype = self
            .program
            .callable_prototypes()
            .get(prototype_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        if captures.len() != prototype.capture_slots.len()
            || captures.len() != prototype.capture_source_slots.len()
            || captures.len() != prototype.capture_modes.len()
        {
            return Err(VmError::InvalidCallablePrototype(prototype_id));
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
                    super::CaptureBindingMode::Borrow | super::CaptureBindingMode::BorrowMut
                ) {
                let absolute = active_base
                    .checked_add(usize::from(*source))
                    .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
                if absolute >= self.locals.len() {
                    return Err(VmError::InvalidCallablePrototype(prototype_id));
                }
                let cell = self
                    .capture_cells
                    .entry(absolute)
                    .or_insert_with(|| Rc::new(RefCell::new(value)))
                    .clone();
                self.locals[absolute] = cell.borrow().clone();
                cell
            } else {
                Rc::new(RefCell::new(value))
            };
            cells.push(cell);
        }
        let env: CallableEnvironment = Rc::new(cells);
        Ok(Value::Callable(Rc::new(CallableValue {
            prototype_id,
            kind: prototype.kind,
            env: Some(env),
        })))
    }

    fn call_value(&mut self, argc: u8) -> VmResult<()> {
        if self.frames.len() >= self.max_script_call_depth {
            return Err(VmError::CallStackOverflow);
        }
        let operand_count = argc as usize + 1;
        if self.stack.len() < operand_count {
            return Err(VmError::StackUnderflow);
        }
        let stack_base = self.stack.len() - operand_count;
        let mut operands = self.stack.split_off(stack_base);
        let callable = match operands.remove(0) {
            Value::Callable(callable) => callable,
            _ => return Err(VmError::InvalidCallable),
        };
        let prototype = self
            .program
            .callable_prototypes()
            .get(callable.prototype_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(callable.prototype_id))?;
        if prototype.frame_local_count > MAX_FRAME_LOCAL_COUNT {
            return Err(VmError::FrameAllocationLimit {
                requested: prototype.frame_local_count,
                limit: MAX_FRAME_LOCAL_COUNT,
            });
        }
        if prototype.arity != argc || prototype.parameter_slots.len() != operands.len() {
            return Err(VmError::InvalidCallArity {
                import: String::from("script callable"),
                expected: prototype.arity,
                got: argc,
            });
        }
        match prototype.target {
            CallableTarget::HostImport(index) => {
                self.stack.extend(operands);
                self.call_host(index, argc)
            }
            CallableTarget::ScriptFunction(function_id) => {
                let function = self
                    .program
                    .script_functions()
                    .get(function_id as usize)
                    .cloned()
                    .ok_or(VmError::InvalidCallablePrototype(callable.prototype_id))?;
                let inherited = {
                    let base = self.active_local_base();
                    let count = self
                        .frames
                        .last()
                        .map_or(self.locals.len(), |frame| frame.local_count);
                    let end = checked_frame_end(base, count)?;
                    let locals = self
                        .locals
                        .get(base..end)
                        .ok_or(VmError::InvalidFrameState(
                            "active local frame range is invalid",
                        ))?;
                    locals
                        .iter()
                        .enumerate()
                        .filter_map(|(slot, value)| match value {
                            Value::Callable(_) => Some((slot, value.clone())),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                };
                let local_base = self.locals.len();
                let local_end = checked_frame_end(local_base, prototype.frame_local_count)?;
                self.locals.resize(local_end, Value::Null);
                for binding in self.program.root_callable_bindings() {
                    // Mirror the interpreter's `enter_script_frame`: every
                    // root binding must fit the callee frame and reference a
                    // known prototype; a malformed program errors instead of
                    // silently skipping the slot.
                    let binding_prototype = self
                        .program
                        .callable_prototypes()
                        .get(binding.prototype_id as usize)
                        .ok_or(VmError::InvalidCallablePrototype(binding.prototype_id))?;
                    let slot = binding.local_slot as usize;
                    if slot >= prototype.frame_local_count {
                        return Err(VmError::InvalidFrameState(
                            "root callable binding is outside the script frame",
                        ));
                    }
                    self.locals[local_base + slot] = Value::Callable(Rc::new(CallableValue {
                        prototype_id: binding.prototype_id,
                        kind: binding_prototype.kind,
                        env: None,
                    }));
                }
                for (slot, value) in inherited {
                    if slot < prototype.frame_local_count {
                        self.locals[local_base + slot] = value;
                    }
                }
                for (slot, argument) in prototype.parameter_slots.iter().zip(operands) {
                    let slot = *slot as usize;
                    if slot >= prototype.frame_local_count {
                        return Err(VmError::InvalidCallablePrototype(callable.prototype_id));
                    }
                    self.locals[local_base + slot] = argument;
                }
                if let Some(env) = &callable.env {
                    for (slot, cell) in prototype.capture_slots.iter().zip(env.iter()) {
                        let slot = *slot as usize;
                        if slot >= prototype.frame_local_count {
                            return Err(VmError::InvalidCallablePrototype(callable.prototype_id));
                        }
                        let absolute = local_base + slot;
                        self.locals[absolute] = cell.borrow().clone();
                        if prototype.self_slot != Some(slot as u16) {
                            self.capture_cells.insert(absolute, cell.clone());
                        }
                    }
                }
                if let Some(slot) = prototype.self_slot {
                    let slot = slot as usize;
                    if slot >= prototype.frame_local_count {
                        return Err(VmError::InvalidCallablePrototype(callable.prototype_id));
                    }
                    self.locals[local_base + slot] = Value::Callable(callable.clone());
                }
                self.frames.push(ExecutionFrame {
                    return_ip: self.ip,
                    operand_stack_base: stack_base,
                    local_base,
                    local_count: prototype.frame_local_count,
                    prototype_id: callable.prototype_id,
                });
                self.ip = function.entry_ip as usize;
                Ok(())
            }
        }
    }

    /// Execute a static `CallScript(prototype_id, argc)` instruction.
    ///
    /// Mirrors [`Self::call_value`] but resolves the callee from the static
    /// prototype metadata: no runtime callable value exists, so
    /// capture- or self-requiring prototypes fail with
    /// [`VmError::CallScriptRequiresEnvironment`] and host-import prototypes
    /// are never routed to the host path.
    fn call_script(&mut self, prototype_id: u32, argc: u8) -> VmResult<()> {
        // Mirror the interpreter contract: the operand underflow check comes
        // before any prototype-driven rejection so a malformed call with a
        // short stack reports `StackUnderflow`, not an environment error.
        let operand_count = argc as usize;
        if self.stack.len() < operand_count {
            return Err(VmError::StackUnderflow);
        }
        let prototype = self
            .program
            .callable_prototypes()
            .get(prototype_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        if prototype.frame_local_count > MAX_FRAME_LOCAL_COUNT {
            return Err(VmError::FrameAllocationLimit {
                requested: prototype.frame_local_count,
                limit: MAX_FRAME_LOCAL_COUNT,
            });
        }
        // A static script call can never supply a callable environment.
        if !prototype.capture_slots.is_empty() || prototype.self_slot.is_some() {
            return Err(VmError::CallScriptRequiresEnvironment(prototype_id));
        }
        let stack_base = self.stack.len() - operand_count;
        let operands = self.stack.split_off(stack_base);
        if prototype.arity != argc || prototype.parameter_slots.len() != operands.len() {
            return Err(VmError::InvalidCallArity {
                import: String::from("script call"),
                expected: prototype.arity,
                got: argc,
            });
        }
        let CallableTarget::ScriptFunction(function_id) = prototype.target else {
            // `CallScript` is a static script-function call and must never
            // route a host-import prototype to the host path.
            return Err(VmError::InvalidCallablePrototype(prototype_id));
        };
        if self.frames.len() >= self.max_script_call_depth {
            return Err(VmError::CallStackOverflow);
        }
        let function = self
            .program
            .script_functions()
            .get(function_id as usize)
            .cloned()
            .ok_or(VmError::InvalidCallablePrototype(prototype_id))?;
        let inherited = {
            let base = self.active_local_base();
            let count = self
                .frames
                .last()
                .map_or(self.locals.len(), |frame| frame.local_count);
            let end = checked_frame_end(base, count)?;
            let locals = self
                .locals
                .get(base..end)
                .ok_or(VmError::InvalidFrameState(
                    "active local frame range is invalid",
                ))?;
            locals
                .iter()
                .enumerate()
                .filter_map(|(slot, value)| match value {
                    Value::Callable(_) => Some((slot, value.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let local_base = self.locals.len();
        let local_end = checked_frame_end(local_base, prototype.frame_local_count)?;
        self.locals.resize(local_end, Value::Null);
        for binding in self.program.root_callable_bindings() {
            // Mirror the interpreter's `enter_script_frame`: every root
            // binding must fit the callee frame and reference a known
            // prototype; a malformed program errors instead of silently
            // skipping the slot.
            let binding_prototype = self
                .program
                .callable_prototypes()
                .get(binding.prototype_id as usize)
                .ok_or(VmError::InvalidCallablePrototype(binding.prototype_id))?;
            let slot = binding.local_slot as usize;
            if slot >= prototype.frame_local_count {
                return Err(VmError::InvalidFrameState(
                    "root callable binding is outside the script frame",
                ));
            }
            self.locals[local_base + slot] = Value::Callable(Rc::new(CallableValue {
                prototype_id: binding.prototype_id,
                kind: binding_prototype.kind,
                env: None,
            }));
        }
        for (slot, value) in inherited {
            if slot < prototype.frame_local_count {
                self.locals[local_base + slot] = value;
            }
        }
        for (slot, argument) in prototype.parameter_slots.iter().zip(operands) {
            let slot = *slot as usize;
            if slot >= prototype.frame_local_count {
                return Err(VmError::InvalidCallablePrototype(prototype_id));
            }
            self.locals[local_base + slot] = argument;
        }
        self.frames.push(ExecutionFrame {
            return_ip: self.ip,
            operand_stack_base: stack_base,
            local_base,
            local_count: prototype.frame_local_count,
            prototype_id,
        });
        self.ip = function.entry_ip as usize;
        Ok(())
    }

    fn return_from_frame(&mut self) -> VmResult<bool> {
        let Some(frame) = self.frames.pop() else {
            return Ok(false);
        };
        if self.stack.len() < frame.operand_stack_base {
            return Err(VmError::StackUnderflow);
        }
        let result = if self.stack.len() > frame.operand_stack_base {
            self.stack.pop().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        self.stack.truncate(frame.operand_stack_base);
        let frame_end = checked_frame_end(frame.local_base, frame.local_count)?;
        self.capture_cells
            .retain(|absolute, _| *absolute < frame.local_base || *absolute >= frame_end);
        self.locals.truncate(frame.local_base);
        self.ip = frame.return_ip;
        self.stack.push(result);
        Ok(true)
    }

    pub fn run(&mut self) -> VmResult<VmStatus> {
        if let Some((requested, limit)) = self.frame_allocation_error {
            return Err(VmError::FrameAllocationLimit { requested, limit });
        }
        loop {
            self.charge_fuel()?;
            let raw = self.read_u8()?;
            let opcode = OpCode::try_from(raw).map_err(|()| VmError::InvalidOpcode(raw))?;
            match opcode {
                OpCode::Nop => {}
                OpCode::Ret => {
                    if !self.return_from_frame()? {
                        return Ok(VmStatus::Halted);
                    }
                }
                OpCode::Ldc => {
                    let index = self.read_u32()?;
                    let value = self
                        .program
                        .constants()
                        .get(index as usize)
                        .cloned()
                        .ok_or(VmError::InvalidConstant(index))?;
                    self.stack.push(value);
                }
                OpCode::Add => self.add()?,
                OpCode::Sub => {
                    self.numeric_binary(|lhs, rhs| Ok(lhs.wrapping_sub(rhs)), |lhs, rhs| lhs - rhs)?
                }
                OpCode::Mul => {
                    self.numeric_binary(|lhs, rhs| Ok(lhs.wrapping_mul(rhs)), |lhs, rhs| lhs * rhs)?
                }
                OpCode::Div => self.numeric_binary(checked_int_div, |lhs, rhs| lhs / rhs)?,
                OpCode::Neg => self.neg()?,
                OpCode::Ceq => {
                    let rhs = self.pop()?;
                    let lhs = self.pop()?;
                    self.stack.push(Value::Bool(lhs == rhs));
                }
                OpCode::Clt => self.numeric_compare(|lhs, rhs| lhs < rhs, |lhs, rhs| lhs < rhs)?,
                OpCode::Cgt => self.numeric_compare(|lhs, rhs| lhs > rhs, |lhs, rhs| lhs > rhs)?,
                OpCode::Br => {
                    let target = self.read_u32()?;
                    self.jump(target)?;
                }
                OpCode::Brfalse => {
                    let target = self.read_u32()?;
                    if !self.pop_bool()? {
                        self.jump(target)?;
                    }
                }
                OpCode::Pop => {
                    self.pop()?;
                }
                OpCode::Dup => {
                    let value = self.stack.last().cloned().ok_or(VmError::StackUnderflow)?;
                    self.stack.push(value);
                }
                OpCode::Ldloc => {
                    let index = self.read_u8()?;
                    let absolute = self.absolute_local(index)?;
                    let value = self.capture_cells.get(&absolute).map_or_else(
                        || self.locals[absolute].clone(),
                        |cell| cell.borrow().clone(),
                    );
                    self.stack.push(value);
                }
                OpCode::Stloc => {
                    let index = self.read_u8()?;
                    let absolute = self.absolute_local(index)?;
                    let value = self.pop()?;
                    if let Some(cell) = self.capture_cells.get(&absolute).cloned() {
                        if Self::value_references_capture_cell(&value, &cell, &mut Vec::new()) {
                            return Err(VmError::HostError(
                                "callable capture ownership cycle is unsupported",
                            ));
                        }
                        *cell.borrow_mut() = value.clone();
                    }
                    self.locals[absolute] = value;
                }

                OpCode::Call => {
                    let index = self.read_u16()?;
                    let arity = self.read_u8()?;
                    self.call_host(index, arity)?;
                }
                OpCode::CallValue => {
                    let arity = self.read_u8()?;
                    self.call_value(arity)?;
                }
                OpCode::CallScript => {
                    let prototype_id = self.read_u32()?;
                    let arity = self.read_u8()?;
                    self.call_script(prototype_id, arity)?;
                }

                OpCode::Shl => {
                    let rhs = self.pop_shift()?;
                    let lhs = self.pop_int()?;
                    self.stack.push(Value::Int(lhs.wrapping_shl(rhs)));
                }
                OpCode::Shr => {
                    let rhs = self.pop_shift()?;
                    let lhs = self.pop_int()?;
                    self.stack.push(Value::Int(lhs.wrapping_shr(rhs)));
                }
                OpCode::Mod => self.numeric_binary(checked_int_rem, |lhs, rhs| lhs % rhs)?,
                OpCode::And => {
                    let rhs = self.pop_bool()?;
                    let lhs = self.pop_bool()?;
                    self.stack.push(Value::Bool(lhs && rhs));
                }
                OpCode::Or => {
                    let rhs = self.pop_bool()?;
                    let lhs = self.pop_bool()?;
                    self.stack.push(Value::Bool(lhs || rhs));
                }
                OpCode::Not => {
                    let value = self.pop_bool()?;
                    self.stack.push(Value::Bool(!value));
                }
                OpCode::Lshr => {
                    let rhs = self.pop_shift()?;
                    let lhs = self.pop_int()?;
                    self.stack.push(Value::Int(((lhs as u64) >> rhs) as i64));
                }
            }
        }
    }

    fn value_references_capture_cell(
        value: &Value,
        target: &Rc<RefCell<Value>>,
        visited_cells: &mut Vec<usize>,
    ) -> bool {
        match value {
            Value::Callable(callable) => {
                let Some(environment) = callable.env.as_ref() else {
                    return false;
                };
                for cell in environment.iter() {
                    if Rc::ptr_eq(cell, target) {
                        return true;
                    }
                    let identity = Rc::as_ptr(cell) as usize;
                    if !visited_cells.contains(&identity) {
                        visited_cells.push(identity);
                        if Self::value_references_capture_cell(
                            &cell.borrow(),
                            target,
                            visited_cells,
                        ) {
                            return true;
                        }
                    }
                }
                false
            }
            Value::Array(values) => values
                .iter()
                .any(|value| Self::value_references_capture_cell(value, target, visited_cells)),
            Value::Map(values) => values.iter().any(|(key, value)| {
                Self::value_references_capture_cell(key, target, visited_cells)
                    || Self::value_references_capture_cell(value, target, visited_cells)
            }),
            _ => false,
        }
    }

    pub fn stack(&self) -> &[Value] {
        &self.stack
    }

    pub fn resolve_exported_callable(&self, name: &str) -> Option<Value> {
        let exported = self
            .program
            .exported_callables()
            .iter()
            .find(|exported| exported.name == name)?;
        self.locals
            .get(exported.local_slot as usize)
            .filter(|value| matches!(value, Value::Callable(_)))
            .cloned()
    }

    pub fn locals(&self) -> &[Value] {
        &self.locals
    }

    pub fn set_local(&mut self, index: u8, value: Value) -> VmResult<()> {
        self.store_local(index, value)
    }

    pub fn ip(&self) -> usize {
        self.ip
    }

    pub fn context(&self) -> &C {
        &self.context
    }

    pub fn context_mut(&mut self) -> &mut C {
        &mut self.context
    }

    pub fn into_context(self) -> C {
        self.context
    }

    pub fn set_fuel(&mut self, fuel: u64) {
        self.fuel = Some(fuel);
    }

    pub fn max_script_call_depth(&self) -> usize {
        self.max_script_call_depth
    }

    pub fn set_max_script_call_depth(&mut self, limit: usize) -> VmResult<()> {
        if limit == 0 {
            return Err(VmError::InvalidCallStackLimit(limit));
        }
        self.max_script_call_depth = limit;
        Ok(())
    }

    pub fn clear_fuel(&mut self) {
        self.fuel = None;
    }

    pub fn fuel(&self) -> Option<u64> {
        self.fuel
    }

    pub fn add_fuel(&mut self, fuel: u64) -> VmResult<()> {
        self.fuel = Some(
            self.fuel
                .unwrap_or(0)
                .checked_add(fuel)
                .ok_or(VmError::FuelOverflow)?,
        );
        Ok(())
    }

    fn charge_fuel(&mut self) -> VmResult<()> {
        let Some(remaining) = self.fuel else {
            return Ok(());
        };
        if remaining == 0 {
            return Err(VmError::OutOfFuel {
                needed: 1,
                remaining: 0,
            });
        }
        self.fuel = Some(remaining - 1);
        Ok(())
    }

    fn call_host(&mut self, index: u16, arity: u8) -> VmResult<()> {
        if let Some(result) = self.call_core_builtin(index, arity) {
            return result;
        }
        let import = self
            .program
            .imports()
            .get(usize::from(index))
            .ok_or(VmError::InvalidCall(index))?;
        if import.arity != arity {
            return Err(VmError::InvalidCallArity {
                import: import.name.clone(),
                expected: import.arity,
                got: arity,
            });
        }
        let argument_count = usize::from(arity);
        let argument_start = self
            .stack
            .len()
            .checked_sub(argument_count)
            .ok_or(VmError::StackUnderflow)?;
        let arguments = &self.stack[argument_start..];
        let result = if let Some(function) = self.host_functions.get(usize::from(index)).copied() {
            function(&mut self.context, arguments)
        } else if let Some(dispatcher) = self.host_dispatcher {
            dispatcher(&mut self.context, import.name.as_str(), arguments)
        } else {
            return Err(VmError::HostCallsUnavailable(index));
        }
        .map_err(|error| VmError::HostError(error.message()))?;
        self.stack.truncate(argument_start);
        if let Some(value) = result {
            self.stack.push(value);
        }
        Ok(())
    }

    fn call_core_builtin(&mut self, index: u16, arity: u8) -> Option<VmResult<()>> {
        use super::generated_builtin_ids::{
            ARRAY_NEW_CALL_INDEX, ARRAY_PUSH_CALL_INDEX, BIND_CALLABLE_CALL_INDEX,
            CHECKED_INT_FROM_NUMBER_CALL_INDEX, COMPAT_TEXT_TO_UNITS_CALL_INDEX,
            COMPAT_UNITS_TO_TEXT_CALL_INDEX, CONCAT_CALL_INDEX, DETACH_LOCAL_CALL_INDEX,
            GET_CALL_INDEX, HAS_CALL_INDEX, JSON_DECODE_TYPED_CALL_INDEX,
            JSON_ENCODE_TYPED_CALL_INDEX, LOGICAL_RENDER_CALL_INDEX, MAP_EDIT_CALL_INDEX,
            MAP_NEW_CALL_INDEX, SET_CALL_INDEX,
        };

        Some(match index {
            CONCAT_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("concat", arity, 2) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(2) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let lhs = self.stack[start].clone();
                let rhs = self.stack[start + 1].clone();
                let result = match (lhs, rhs) {
                    (Value::String(lhs), Value::String(rhs)) => {
                        let mut value = String::with_capacity(lhs.len() + rhs.len());
                        value.push_str(&lhs);
                        value.push_str(&rhs);
                        Value::string(value)
                    }
                    (Value::Bytes(lhs), Value::Bytes(rhs)) => {
                        let mut value = Vec::with_capacity(lhs.len() + rhs.len());
                        value.extend_from_slice(&lhs);
                        value.extend_from_slice(&rhs);
                        Value::bytes(value)
                    }
                    (Value::Array(lhs), Value::Array(rhs)) => {
                        let mut value = Vec::with_capacity(lhs.len() + rhs.len());
                        value.extend_from_slice(&lhs);
                        value.extend_from_slice(&rhs);
                        Value::array(value)
                    }
                    _ => return Some(Err(VmError::TypeMismatch("concat operands"))),
                };
                self.stack.truncate(start);
                self.stack.push(result);
                Ok(())
            }
            ARRAY_NEW_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("array_new", arity, 0) {
                    return Some(Err(error));
                }
                self.stack.push(Value::array(Vec::new()));
                Ok(())
            }
            ARRAY_PUSH_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("array_push", arity, 2) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(2) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let value = self.stack[start + 1].clone();
                let Value::Array(mut values) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("array")));
                };
                Rc::make_mut(&mut values).push(value);
                self.stack.truncate(start);
                self.stack.push(Value::Array(values));
                Ok(())
            }
            MAP_NEW_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("map_new", arity, 0) {
                    return Some(Err(error));
                }
                self.stack.push(Value::map(Vec::new()));
                Ok(())
            }
            GET_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("get", arity, 2) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(2) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let key = self.stack[start + 1].clone();
                let Value::Map(entries) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("map")));
                };
                let Some(value) = entries
                    .iter()
                    .find(|(current, _)| current == &key)
                    .map(|(_, value)| value.clone())
                else {
                    return Some(Err(VmError::HostError("map key not found")));
                };
                self.stack.truncate(start);
                self.stack.push(value);
                Ok(())
            }
            HAS_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("has", arity, 2) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(2) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let key = self.stack[start + 1].clone();
                let present = match &self.stack[start] {
                    Value::Map(entries) => entries.iter().any(|(current, _)| current == &key),
                    _ => return Some(Err(VmError::TypeMismatch("map"))),
                };
                self.stack.truncate(start);
                self.stack.push(Value::Bool(present));
                Ok(())
            }
            SET_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("set", arity, 3) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(3) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let key = self.stack[start + 1].clone();
                let value = self.stack[start + 2].clone();
                let Value::Map(mut entries) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("map")));
                };
                let mutable = Rc::make_mut(&mut entries);
                if let Some((_, current)) = mutable.iter_mut().find(|(current, _)| current == &key)
                {
                    *current = value;
                } else {
                    mutable.push((key, value));
                }
                self.stack.truncate(start);
                self.stack.push(Value::Map(entries));
                Ok(())
            }
            MAP_EDIT_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("__map_edit", arity, 4) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(4) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let key = self.stack[start + 1].clone();
                let value = self.stack[start + 2].clone();
                let remove = match &self.stack[start + 3] {
                    Value::Bool(flag) => *flag,
                    _ => return Some(Err(VmError::TypeMismatch("bool"))),
                };
                if matches!(key, Value::Callable(_)) {
                    return Some(Err(VmError::HostError(
                        "callable values are not supported as map keys",
                    )));
                }
                let Value::Map(mut entries) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("map")));
                };
                let mutable = Rc::make_mut(&mut entries);
                if remove {
                    mutable.retain(|(current, _)| current != &key);
                } else if let Some((_, current)) =
                    mutable.iter_mut().find(|(current, _)| current == &key)
                {
                    *current = value;
                } else {
                    mutable.push((key, value));
                }
                self.stack.truncate(start);
                self.stack.push(Value::Map(entries));
                Ok(())
            }
            DETACH_LOCAL_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("__detach_local", arity, 1) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(1) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let slot = match self.stack.get(start) {
                    Some(Value::Int(value)) => match u8::try_from(*value) {
                        Ok(value) => value,
                        Err(_) => return Some(Err(VmError::TypeMismatch("local slot"))),
                    },
                    _ => return Some(Err(VmError::TypeMismatch("local slot"))),
                };
                let absolute = match self.absolute_local(slot) {
                    Ok(value) => value,
                    Err(error) => return Some(Err(error)),
                };
                self.capture_cells.remove(&absolute);
                self.locals[absolute] = Value::Null;
                self.stack.truncate(start);
                Ok(())
            }
            BIND_CALLABLE_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("__bind_callable", arity, 2) {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(2) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let prototype_id = match self.stack.get(start) {
                    Some(Value::Int(value)) => match u32::try_from(*value) {
                        Ok(value) => value,
                        Err(_) => {
                            return Some(Err(VmError::InvalidCallablePrototype(u32::MAX)));
                        }
                    },
                    _ => return Some(Err(VmError::TypeMismatch("callable prototype id"))),
                };
                let captures = match self.stack.get(start + 1).cloned() {
                    Some(Value::Array(values)) => values.as_ref().clone(),
                    _ => return Some(Err(VmError::TypeMismatch("callable captures"))),
                };
                let callable = match self.bind_callable_value(prototype_id, captures) {
                    Ok(value) => value,
                    Err(error) => return Some(Err(error)),
                };
                self.stack.truncate(start);
                self.stack.push(callable);
                Ok(())
            }
            JSON_DECODE_TYPED_CALL_INDEX
            | JSON_ENCODE_TYPED_CALL_INDEX
            | LOGICAL_RENDER_CALL_INDEX => {
                return Some(Err(VmError::InvalidCall(index)));
            }
            CHECKED_INT_FROM_NUMBER_CALL_INDEX => {
                if let Err(error) =
                    self.require_builtin_arity("__checked_int_from_number", arity, 1)
                {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(1) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let value = match self.stack.get(start) {
                    Some(Value::Int(value)) => *value,
                    Some(Value::Float(value)) => match checked_float_to_int(*value) {
                        Some(value) => value,
                        None => return Some(Err(VmError::HostError("assertion failed"))),
                    },
                    _ => return Some(Err(VmError::TypeMismatch("number"))),
                };
                self.stack.truncate(start);
                self.stack.push(Value::Int(value));
                Ok(())
            }
            COMPAT_UNITS_TO_TEXT_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("__compat_units_to_text", arity, 1)
                {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(1) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let Value::Array(values) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("array")));
                };
                let mut units = Vec::with_capacity(values.len());
                for value in values.iter() {
                    match value {
                        Value::Int(unit) if (0..=0xFFFF).contains(unit) => units.push(*unit as u16),
                        _ => return Some(Err(VmError::TypeMismatch("UTF-16 code unit"))),
                    }
                }
                let text = String::from_utf16_lossy(&units);
                self.stack.truncate(start);
                self.stack.push(Value::string(text));
                Ok(())
            }
            COMPAT_TEXT_TO_UNITS_CALL_INDEX => {
                if let Err(error) = self.require_builtin_arity("__compat_text_to_units", arity, 1)
                {
                    return Some(Err(error));
                }
                let start = match self.stack.len().checked_sub(1) {
                    Some(start) => start,
                    None => return Some(Err(VmError::StackUnderflow)),
                };
                let Value::String(text) = self.stack[start].clone() else {
                    return Some(Err(VmError::TypeMismatch("string")));
                };
                let units = text
                    .encode_utf16()
                    .map(|unit| Value::Int(i64::from(unit)))
                    .collect();
                self.stack.truncate(start);
                self.stack.push(Value::array(units));
                Ok(())
            }
            _ => return None,
        })
    }

    fn require_builtin_arity(&self, name: &str, got: u8, expected: u8) -> VmResult<()> {
        if got == expected {
            Ok(())
        } else {
            Err(VmError::InvalidCallArity {
                import: name.into(),
                expected,
                got,
            })
        }
    }

    fn add(&mut self) -> VmResult<()> {
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        match (lhs, rhs) {
            (Value::Int(lhs), Value::Int(rhs)) => {
                self.stack.push(Value::Int(lhs.wrapping_add(rhs)));
            }
            (Value::Int(lhs), Value::Float(rhs)) => {
                self.stack.push(Value::Float(lhs as f64 + rhs));
            }
            (Value::Float(lhs), Value::Int(rhs)) => {
                self.stack.push(Value::Float(lhs + rhs as f64));
            }
            (Value::Float(lhs), Value::Float(rhs)) => {
                self.stack.push(Value::Float(lhs + rhs));
            }
            (Value::String(lhs), Value::String(rhs)) => {
                let mut value = String::with_capacity(lhs.len() + rhs.len());
                value.push_str(lhs.as_str());
                value.push_str(rhs.as_str());
                self.stack.push(Value::string(value));
            }
            (Value::Bytes(lhs), Value::Bytes(rhs)) => {
                let mut value = Vec::with_capacity(lhs.len() + rhs.len());
                value.extend_from_slice(lhs.as_slice());
                value.extend_from_slice(rhs.as_slice());
                self.stack.push(Value::bytes(value));
            }
            (Value::Array(lhs), Value::Array(rhs)) => {
                let mut value = Vec::with_capacity(lhs.len() + rhs.len());
                value.extend(lhs.iter().cloned());
                value.extend(rhs.iter().cloned());
                self.stack.push(Value::array(value));
            }
            _ => {
                return Err(VmError::TypeMismatch(
                    "number, string/string, bytes/bytes, or array/array",
                ));
            }
        }
        Ok(())
    }

    fn neg(&mut self) -> VmResult<()> {
        match self.pop_numeric()? {
            NumericValue::Int(value) => self.stack.push(Value::Int(value.wrapping_neg())),
            NumericValue::Float(value) => self.stack.push(Value::Float(-value)),
        }
        Ok(())
    }

    fn numeric_binary(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> VmResult<i64>,
        float_op: impl FnOnce(f64, f64) -> f64,
    ) -> VmResult<()> {
        let rhs = self.pop_numeric()?;
        let lhs = self.pop_numeric()?;
        match (lhs, rhs) {
            (NumericValue::Int(lhs), NumericValue::Int(rhs)) => {
                self.stack.push(Value::Int(int_op(lhs, rhs)?));
            }
            (lhs, rhs) => {
                self.stack
                    .push(Value::Float(float_op(as_float(lhs), as_float(rhs))));
            }
        }
        Ok(())
    }

    fn numeric_compare(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> bool,
        float_op: impl FnOnce(f64, f64) -> bool,
    ) -> VmResult<()> {
        let rhs = self.pop_numeric()?;
        let lhs = self.pop_numeric()?;
        let result = match (lhs, rhs) {
            (NumericValue::Int(lhs), NumericValue::Int(rhs)) => int_op(lhs, rhs),
            (lhs, rhs) => float_op(as_float(lhs), as_float(rhs)),
        };
        self.stack.push(Value::Bool(result));
        Ok(())
    }

    fn pop(&mut self) -> VmResult<Value> {
        self.stack.pop().ok_or(VmError::StackUnderflow)
    }

    fn pop_numeric(&mut self) -> VmResult<NumericValue> {
        match self.pop()? {
            Value::Int(value) => Ok(NumericValue::Int(value)),
            Value::Float(value) => Ok(NumericValue::Float(value)),
            _ => Err(VmError::TypeMismatch("number")),
        }
    }

    fn pop_int(&mut self) -> VmResult<i64> {
        match self.pop()? {
            Value::Int(value) => Ok(value),
            _ => Err(VmError::TypeMismatch("int")),
        }
    }

    fn pop_bool(&mut self) -> VmResult<bool> {
        match self.pop()? {
            Value::Bool(value) => Ok(value),
            _ => Err(VmError::TypeMismatch("bool")),
        }
    }

    fn pop_shift(&mut self) -> VmResult<u32> {
        let value = self.pop_int()?;
        if !(0..=63).contains(&value) {
            return Err(VmError::InvalidShift(value));
        }
        Ok(value as u32)
    }

    fn store_local(&mut self, index: u8, value: Value) -> VmResult<()> {
        let absolute = self.absolute_local(index)?;
        if let Some(cell) = self.capture_cells.get(&absolute) {
            *cell.borrow_mut() = value.clone();
        }
        self.locals[absolute] = value;
        Ok(())
    }

    fn jump(&mut self, target: u32) -> VmResult<()> {
        let target_index = target as usize;
        if target_index >= self.program.code().len() {
            return Err(VmError::InvalidJump(target));
        }
        if !self.program.function_regions().is_empty() {
            let expected_prototype = self.frames.last().map(|frame| frame.prototype_id);
            let target_prototype = self
                .program
                .function_regions()
                .iter()
                .find(|region| {
                    region.start_ip as usize <= target_index
                        && target_index < region.end_ip as usize
                })
                .and_then(|region| region.prototype_id);
            if target_prototype != expected_prototype {
                return Err(VmError::InvalidJump(target));
            }
        }
        self.ip = target_index;
        Ok(())
    }

    fn read_u8(&mut self) -> VmResult<u8> {
        let value = *self
            .program
            .code()
            .get(self.ip)
            .ok_or(VmError::BytecodeBounds)?;
        self.ip += 1;
        Ok(value)
    }

    fn read_u16(&mut self) -> VmResult<u16> {
        Ok(u16::from_le_bytes(self.read_array()?))
    }

    fn read_u32(&mut self) -> VmResult<u32> {
        Ok(u32::from_le_bytes(self.read_array()?))
    }

    fn read_array<const N: usize>(&mut self) -> VmResult<[u8; N]> {
        let end = self.ip.checked_add(N).ok_or(VmError::BytecodeBounds)?;
        let bytes = self
            .program
            .code()
            .get(self.ip..end)
            .ok_or(VmError::BytecodeBounds)?;
        self.ip = end;
        bytes.try_into().map_err(|_| VmError::BytecodeBounds)
    }
}

fn as_float(value: NumericValue) -> f64 {
    match value {
        NumericValue::Int(value) => value as f64,
        NumericValue::Float(value) => value,
    }
}

/// Convert a finite, exactly representable float into a signed integer.
///
/// Mirrors the std conversion domain: `i64::MAX as f64` rounds up to 2^63, so
/// the accepted upper bound is strict, and any fractional or subnormal value
/// fails the exactness check after truncation.
fn checked_float_to_int(value: f64) -> Option<i64> {
    if !value.is_finite() || value < i64::MIN as f64 || value >= i64::MAX as f64 {
        return None;
    }
    let converted = value as i64;
    (converted as f64 == value).then_some(converted)
}

fn checked_int_div(lhs: i64, rhs: i64) -> VmResult<i64> {
    if rhs == 0 {
        return Err(VmError::DivisionByZero);
    }
    if lhs == i64::MIN && rhs == -1 {
        return Err(VmError::IntegerOverflow("division"));
    }
    Ok(lhs / rhs)
}

fn checked_int_rem(lhs: i64, rhs: i64) -> VmResult<i64> {
    if rhs == 0 {
        return Err(VmError::DivisionByZero);
    }
    if lhs == i64::MIN && rhs == -1 {
        return Err(VmError::IntegerOverflow("remainder"));
    }
    Ok(lhs % rhs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_program_oversized_root_frame_does_not_allocate_or_run() {
        let program = Program::new(Vec::new(), vec![OpCode::Ret as u8], Vec::new())
            .with_local_count(1_000_000);
        assert!(matches!(
            Vm::try_new(program.clone()),
            Err(VmError::FrameAllocationLimit {
                requested: 1_000_000,
                limit: MAX_FRAME_LOCAL_COUNT,
            })
        ));
        let mut vm = Vm::new(program);
        assert!(vm.locals.is_empty());
        assert!(matches!(
            vm.run(),
            Err(VmError::FrameAllocationLimit {
                requested: 1_000_000,
                limit: MAX_FRAME_LOCAL_COUNT,
            })
        ));
    }

    #[test]
    fn checked_frame_end_rejects_usize_overflow() {
        assert!(matches!(
            checked_frame_end(usize::MAX, 1),
            Err(VmError::FrameAllocationLimit {
                requested: 1,
                limit: MAX_FRAME_LOCAL_COUNT,
            })
        ));
    }

    #[test]
    fn map_edit_keeps_null_entry() {
        let program = Program::new(
            vec![
                Value::map(Vec::new()),
                Value::string("present"),
                Value::Null,
                Value::Bool(false),
            ],
            vec![
                OpCode::Ldc as u8,
                0,
                0,
                0,
                0,
                OpCode::Ldc as u8,
                1,
                0,
                0,
                0,
                OpCode::Ldc as u8,
                2,
                0,
                0,
                0,
                OpCode::Ldc as u8,
                3,
                0,
                0,
                0,
                OpCode::Call as u8,
                0x8F,
                0xFF,
                4,
                OpCode::Ret as u8,
            ],
            Vec::new(),
        );
        let mut vm = Vm::new(program);
        assert_eq!(vm.run().expect("map edit should run"), VmStatus::Halted);
        let Value::Map(entries) = vm.stack().last().expect("map edit should return the map") else {
            panic!("map edit should return a map");
        };
        assert!(
            entries
                .iter()
                .any(|(key, value)| key == &Value::string("present") && value == &Value::Null),
            "no-std MapEdit must keep a null entry when remove is false"
        );
    }
    fn checked_int_program(value: Value) -> Program {
        let mut code = vec![OpCode::Ldc as u8];
        code.extend_from_slice(&0u32.to_le_bytes());
        code.push(OpCode::Call as u8);
        code.extend_from_slice(
            &crate::generated_builtin_ids::CHECKED_INT_FROM_NUMBER_CALL_INDEX.to_le_bytes(),
        );
        code.push(1);
        code.push(OpCode::Ret as u8);
        Program::new(vec![value], code, Vec::new())
    }

    #[test]
    fn checked_int_from_number_core_dispatch_preserves_tagged_int_and_exact_floats() {
        let upper = i64::MAX as f64;
        let below_upper = f64::from_bits(upper.to_bits() - 1);
        let cases = [
            (Value::Int((1_i64 << 53) + 1), Value::Int((1_i64 << 53) + 1)),
            (Value::Int(i64::MAX), Value::Int(i64::MAX)),
            (Value::Int(i64::MIN), Value::Int(i64::MIN)),
            (Value::Float(-0.0), Value::Int(0)),
            (Value::Float(i64::MIN as f64), Value::Int(i64::MIN)),
            (Value::Float(below_upper), Value::Int(below_upper as i64)),
        ];
        for (input, expected) in cases {
            let mut vm = Vm::new(checked_int_program(input));
            vm.set_fuel(10_000_000);
            assert_eq!(vm.run().unwrap(), VmStatus::Halted);
            assert_eq!(vm.stack(), core::slice::from_ref(&expected));
            assert!(
                vm.fuel().is_some_and(|remaining| remaining <= 10_000_000),
                "the guest entry must draw on the fresh fuel budget"
            );
        }
    }

    #[test]
    fn checked_int_from_number_core_dispatch_reports_std_error_parity() {
        let upper = i64::MAX as f64;
        for input in [
            Value::Float(f64::NAN),
            Value::Float(upper),
            Value::Float(0.5),
        ] {
            let mut vm = Vm::new(checked_int_program(input));
            vm.set_fuel(10_000_000);
            let error = vm
                .run()
                .expect_err("non-finite or out-of-range float must fail");
            assert_eq!(error, VmError::HostError("assertion failed"));
            assert!(
                vm.fuel().is_some_and(|remaining| remaining <= 10_000_000),
                "the failing guest entry must report remaining fuel"
            );
        }
        let mut vm = Vm::new(checked_int_program(Value::Bool(true)));
        vm.set_fuel(10_000_000);
        let error = vm.run().expect_err("non-number must fail");
        assert_eq!(error, VmError::TypeMismatch("number"));
        assert!(
            vm.fuel().is_some_and(|remaining| remaining <= 10_000_000),
            "the type-rejecting guest entry must report remaining fuel"
        );
    }

    #[test]
    fn checked_int_from_number_core_dispatch_rejects_invalid_arity() {
        for (arity, constants) in [(0u8, Vec::new()), (2u8, vec![Value::Int(1), Value::Int(2)])] {
            let mut code = Vec::new();
            for index in 0..u32::from(arity) {
                code.push(OpCode::Ldc as u8);
                code.extend_from_slice(&index.to_le_bytes());
            }
            code.push(OpCode::Call as u8);
            code.extend_from_slice(
                &crate::generated_builtin_ids::CHECKED_INT_FROM_NUMBER_CALL_INDEX.to_le_bytes(),
            );
            code.push(arity);
            code.push(OpCode::Ret as u8);
            let mut vm = Vm::new(Program::new(constants, code, Vec::new()));
            vm.set_fuel(10_000_000);
            assert!(matches!(
                vm.run(),
                Err(VmError::InvalidCallArity { import, expected: 1, got })
                    if import == "__checked_int_from_number" && got == arity
            ));
        }
    }

    fn text_to_units_program(value: Value) -> Program {
        let mut code = vec![OpCode::Ldc as u8];
        code.extend_from_slice(&0u32.to_le_bytes());
        code.push(OpCode::Call as u8);
        code.extend_from_slice(
            &crate::generated_builtin_ids::COMPAT_TEXT_TO_UNITS_CALL_INDEX.to_le_bytes(),
        );
        code.push(1);
        code.push(OpCode::Ret as u8);
        Program::new(vec![value], code, Vec::new())
    }

    fn run_text_to_units(value: Value) -> Value {
        let mut vm = Vm::new(text_to_units_program(value));
        vm.set_fuel(10_000_000);
        assert_eq!(vm.run().unwrap(), VmStatus::Halted);
        vm.stack()
            .last()
            .expect("compat text-to-units must return a unit array")
            .clone()
    }

    #[test]
    fn compat_text_to_units_core_dispatch_encodes_bmp_text() {
        let value = run_text_to_units(Value::string("Hi\u{263A}"));
        let Value::Array(units) = value else {
            panic!("compat text-to-units must return an array");
        };
        assert_eq!(
            units.as_ref(),
            &vec![Value::Int(0x48), Value::Int(0x69), Value::Int(0x263A)]
        );
    }

    #[test]
    fn compat_text_to_units_core_dispatch_encodes_astral_surrogate_pair() {
        let value = run_text_to_units(Value::string("\u{1F600}"));
        let Value::Array(units) = value else {
            panic!("compat text-to-units must return an array");
        };
        assert_eq!(
            units.as_ref(),
            &vec![Value::Int(0xD83D), Value::Int(0xDE00)]
        );
    }

    #[test]
    fn compat_text_to_units_core_dispatch_encodes_empty_string() {
        let value = run_text_to_units(Value::string(""));
        let Value::Array(units) = value else {
            panic!("compat text-to-units must return an array");
        };
        assert!(units.is_empty());
    }

    #[test]
    fn compat_text_to_units_core_dispatch_rejects_non_string() {
        let mut vm = Vm::new(text_to_units_program(Value::Int(0x48)));
        vm.set_fuel(10_000_000);
        let error = vm.run().expect_err("non-string must fail");
        assert_eq!(error, VmError::TypeMismatch("string"));
    }

    #[test]
    fn compat_text_to_units_core_dispatch_rejects_invalid_arity() {
        for (arity, constants) in [
            (0u8, Vec::new()),
            (2u8, vec![Value::string("a"), Value::string("b")]),
        ] {
            let mut code = Vec::new();
            for index in 0..u32::from(arity) {
                code.push(OpCode::Ldc as u8);
                code.extend_from_slice(&index.to_le_bytes());
            }
            code.push(OpCode::Call as u8);
            code.extend_from_slice(
                &crate::generated_builtin_ids::COMPAT_TEXT_TO_UNITS_CALL_INDEX.to_le_bytes(),
            );
            code.push(arity);
            code.push(OpCode::Ret as u8);
            let mut vm = Vm::new(Program::new(constants, code, Vec::new()));
            vm.set_fuel(10_000_000);
            assert!(matches!(
                vm.run(),
                Err(VmError::InvalidCallArity { import, expected: 1, got })
                    if import == "__compat_text_to_units" && got == arity
            ));
        }
    }
}
