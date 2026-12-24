//! Guest `Result<T, E>` resolution.
//!
//! Runtime values are ordinary maps with `tag: bool` and the active
//! `payload`. A missing payload is null only when the active branch schema
//! allows null. This pass fills constructor schemas from annotations and
//! rejects non-exhaustive or mistyped Result matches before bytecode emission.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::CompileError;
use super::ir::{
    AssignmentKind, ClosureExpr, Expr, FrontendIr, FunctionDecl, FunctionImpl, LocalSlot,
    OptionMethod, OptionMethodSlots, ResultMethod, ResultMethodSlots, SemanticNodeId, Stmt,
    TypeSchema,
};
use super::source_map::Span;

pub(crate) const RESULT_TAG_KEY: &str = "tag";
pub(crate) const RESULT_PAYLOAD_KEY: &str = "payload";

struct Env {
    slots: HashMap<LocalSlot, TypeSchema>,
    /// Declaration-position schemas. Assignments update `slots` only.
    declaration_schemas: HashMap<LocalSlot, TypeSchema>,
    functions: HashMap<u16, FunctionDecl>,
    function_list: Vec<FunctionDecl>,
    function_impls: HashMap<u16, FunctionImpl>,
    struct_schemas: HashMap<String, super::ir::StructDecl>,
    /// Local callable bindings captured for temporary-factory provenance.
    /// Only callable-typed locals are recorded so ordinary value flow does not
    /// retain expression clones in this pass.
    local_defs: HashMap<LocalSlot, LocalDefinition>,
    /// Callable source slots in the current producer lexical scope that may be
    /// written through a shared capture cell. This is a persistent scope fact:
    /// later assignments and branch joins must not re-establish a trusted
    /// `Free` definition or target for those slots.
    volatile_sources: HashSet<LocalSlot>,
    /// Return schema of the function or closure currently being resolved.
    /// `None` at root and inside a callable that does not return `Result`.
    lexical_return: Option<TypeSchema>,
}

#[derive(Clone)]
struct LocalDefinition {
    /// Capture provenance frozen when this value was bound. Reading an alias
    /// or a closure-copied callable must not chase a newer definition of the
    /// slot it was copied from.
    capture: TemporaryCallableCapture,
    /// Immutable callable target resolved at the binding point. Factory calls
    /// through an alias resolve this frozen target rather than the slot's
    /// current definition; `None` means the target is not independently
    /// resolvable and call provenance is `Unknown`.
    target: Option<Arc<CallableTarget>>,
    /// Slot schemas at the definition point, so capture provenance stays
    /// accurate after later bindings change the same slot map.
    slots: HashMap<LocalSlot, TypeSchema>,
}

#[derive(Clone, Debug)]
enum CallableTarget {
    Function(u16),
    Closure(ClosureExpr),
}

pub(crate) fn resolve_result_types(
    ir: &mut FrontendIr,
    entry_local_types: &[super::typing::EntryLocalType],
) -> Result<(), CompileError> {
    let function_list = ir.functions.clone();
    let functions = function_list
        .iter()
        .map(|function| (function.index, function.clone()))
        .collect();
    let mut slots = HashMap::new();
    for entry_local in entry_local_types {
        if let Some(schema) = super::typing::logical_entry_schema(entry_local) {
            slots.insert(entry_local.slot, schema);
        }
    }
    let mut env = Env {
        declaration_schemas: slots.clone(),
        slots,
        functions,
        function_list,
        function_impls: ir.function_impls.clone(),
        struct_schemas: ir.struct_schemas.clone(),
        local_defs: HashMap::new(),
        volatile_sources: HashSet::new(),
        lexical_return: None,
    };
    resolve_stmts(&mut ir.stmts, None, &mut env)?;
    let mut impls = std::mem::take(&mut ir.function_impls);
    resolve_function_impls(&mut impls, &mut env)?;
    ir.function_impls = impls;
    Ok(())
}

fn resolve_function(
    index: u16,
    function_impl: &mut FunctionImpl,
    env: &mut Env,
) -> Result<(), CompileError> {
    let saved = env.slots.clone();
    let saved_defs = env.local_defs.clone();
    let saved_volatile = std::mem::take(&mut env.volatile_sources);
    let saved_return = env.lexical_return.clone();
    if let Some(function) = env.functions.get(&index).cloned() {
        env.lexical_return = function.return_schema.clone();
        for (slot, schema) in function_impl
            .param_slots
            .iter()
            .zip(function.arg_schemas.iter())
        {
            if let Some(schema) = schema {
                env.slots.insert(*slot, schema.clone());
                env.declaration_schemas
                    .entry(*slot)
                    .or_insert(schema.clone());
            }
        }
        seed_captured_schemas(function_impl, env);
        resolve_stmts(
            &mut function_impl.body_stmts,
            function.return_schema.clone(),
            env,
        )?;
        resolve_expr(
            &mut function_impl.body_expr,
            function.return_schema.as_ref(),
            env,
        )?;
    } else {
        seed_captured_schemas(function_impl, env);
        resolve_stmts(&mut function_impl.body_stmts, None, env)?;
        resolve_expr(&mut function_impl.body_expr, None, env)?;
    }
    env.slots = saved;
    env.local_defs = saved_defs;
    env.volatile_sources = saved_volatile;
    env.lexical_return = saved_return;
    Ok(())
}

fn seed_captured_schemas(function_impl: &FunctionImpl, env: &mut Env) {
    for (source, captured) in &function_impl.capture_copies {
        let Some(schema) = env
            .declaration_schemas
            .get(source)
            .cloned()
            .or_else(|| env.slots.get(source).cloned())
        else {
            continue;
        };
        env.slots.insert(*captured, schema.clone());
        env.declaration_schemas.entry(*captured).or_insert(schema);
    }
}

fn resolve_function_impls(
    impls: &mut HashMap<u16, FunctionImpl>,
    env: &mut Env,
) -> Result<(), CompileError> {
    let owners = super::option::local_slot_owners(impls);
    let mut pending: Vec<u16> = impls.keys().copied().collect();
    while !pending.is_empty() {
        let ready = pending.iter().position(|index| {
            impls[index].capture_copies.iter().all(|(source, _)| {
                if env.declaration_schemas.contains_key(source) {
                    return true;
                }
                !matches!(
                    owners.get(source),
                    Some(owner) if *owner != *index && pending.contains(owner)
                )
            })
        });
        let index = match ready {
            Some(position) => pending.remove(position),
            None => pending.remove(0),
        };
        let function_impl = impls.get_mut(&index).expect("pending function impl");
        resolve_function(index, function_impl, env)?;
    }
    Ok(())
}

fn resolve_stmts(
    stmts: &mut [Stmt],
    expected_tail: Option<TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    for stmt in stmts {
        resolve_stmt(stmt, expected_tail.as_ref(), env)?;
    }
    Ok(())
}

fn resolve_stmt(
    stmt: &mut Stmt,
    expected_tail: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    match stmt {
        Stmt::Noop { .. } | Stmt::Break { .. } | Stmt::Continue { .. } => Ok(()),
        Stmt::FuncDecl {
            index, has_impl, ..
        } => {
            if *has_impl {
                let sources = function_capture_targets(*index, env);
                mark_env_volatile_sources(env, sources);
            }
            Ok(())
        }
        Stmt::Let {
            index,
            declared_schema,
            expr,
            ..
        } => {
            resolve_expr(expr, declared_schema.as_ref(), env)?;
            if let Some(schema) = declared_schema
                .clone()
                .or_else(|| infer_schema(expr, env))
                .or_else(|| {
                    super::typing::infer_value_schema(
                        &env.function_list,
                        &env.function_impls,
                        &env.struct_schemas,
                        expr,
                        &env.slots,
                    )
                })
                .filter(|schema| !matches!(schema, TypeSchema::Unknown))
            {
                env.declaration_schemas
                    .entry(*index)
                    .or_insert_with(|| schema.clone());
                env.slots.insert(*index, schema);
            }
            let is_callable = env
                .slots
                .get(index)
                .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }));
            if is_callable {
                let definition = if env.volatile_sources.contains(index) {
                    volatile_definition(&env.slots)
                } else {
                    callable_env_definition(expr, env)
                };
                env.local_defs.insert(*index, definition);
            } else {
                env.local_defs.remove(index);
            }
            Ok(())
        }
        Stmt::Assign {
            kind,
            index,
            expr,
            line,
        } => {
            let expected = env.slots.get(index).cloned();
            if !matches!(kind, AssignmentKind::Set) {
                let _ = (expected_tail, line);
            }
            resolve_expr(expr, expected.as_ref(), env)?;
            if let Some(schema) = infer_schema(expr, env) {
                env.slots.insert(*index, schema);
            }
            let is_callable = env
                .slots
                .get(index)
                .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }));
            if is_callable {
                let definition = if env.volatile_sources.contains(index) {
                    volatile_definition(&env.slots)
                } else {
                    callable_env_definition(expr, env)
                };
                env.local_defs.insert(*index, definition);
            } else {
                env.local_defs.remove(index);
            }
            Ok(())
        }
        Stmt::ClosureLet {
            closure,
            expected_schema,
            ..
        } => resolve_closure(closure, expected_schema.as_ref(), env),
        Stmt::Expr { expr, .. } => {
            resolve_expr(expr, None, env)?;
            let mut written = HashSet::new();
            collect_expr_writes(expr, &mut written);
            invalidate_local_definitions(&mut env.local_defs, &written);
            Ok(())
        }
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            resolve_expr(condition, Some(&TypeSchema::Bool), env)?;
            let mut condition_writes = HashSet::new();
            collect_expr_writes(condition, &mut condition_writes);
            invalidate_local_definitions(&mut env.local_defs, &condition_writes);
            let before_defs = env.local_defs.clone();
            invalidate_local_definitions(&mut env.local_defs, &env.volatile_sources);
            resolve_stmts(then_branch, expected_tail.cloned(), env)?;
            let then_defs = env.local_defs.clone();
            env.local_defs = before_defs.clone();
            invalidate_local_definitions(&mut env.local_defs, &env.volatile_sources);
            resolve_stmts(else_branch, expected_tail.cloned(), env)?;
            let else_defs = env.local_defs.clone();
            let mut joined = join_definitions(&before_defs, &then_defs, &else_defs);
            invalidate_local_definitions(&mut joined, &env.volatile_sources);
            env.local_defs = joined;
            Ok(())
        }
        Stmt::For {
            init,
            condition,
            post,
            body,
            ..
        } => {
            resolve_stmt(init, None, env)?;
            resolve_expr(condition, Some(&TypeSchema::Bool), env)?;
            resolve_stmt(post, None, env)?;
            resolve_stmts(body, None, env)?;
            let mut written = HashSet::new();
            collect_stmt_writes(init, &mut written);
            collect_expr_writes(condition, &mut written);
            collect_stmt_writes(post, &mut written);
            collect_stmt_list_writes(body, &mut written);
            invalidate_local_definitions(&mut env.local_defs, &written);
            Ok(())
        }
        Stmt::While {
            condition, body, ..
        } => {
            resolve_expr(condition, Some(&TypeSchema::Bool), env)?;
            resolve_stmts(body, None, env)?;
            let mut written = HashSet::new();
            collect_expr_writes(condition, &mut written);
            collect_stmt_list_writes(body, &mut written);
            invalidate_local_definitions(&mut env.local_defs, &written);
            Ok(())
        }
        Stmt::Drop { index, .. } => {
            env.slots.remove(index);
            env.local_defs.remove(index);
            Ok(())
        }
    }
}

fn resolve_expr(
    expr: &mut Expr,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    match expr {
        Expr::ResultConstruct {
            ok,
            payload,
            result_schema,
            span,
            ..
        } => resolve_construct(*ok, payload, result_schema, *span, expected, env),
        Expr::ResultMatch {
            value,
            ok_binding,
            ok_expr,
            err_binding,
            err_expr,
            scrutinee_schema,
            span,
            ..
        } => resolve_match(
            value,
            *ok_binding,
            ok_expr,
            *err_binding,
            err_expr,
            scrutinee_schema,
            *span,
            expected,
            env,
        ),
        Expr::ResultQuery { value, span, .. } => {
            resolve_expr(value, None, env)?;
            require_result_schema(
                authoritative_schema(value, env).as_ref(),
                *span,
                "is_ok/is_err",
            )
        }
        Expr::ResultConvert {
            ok,
            value,
            value_slot,
            ok_binding,
            err_binding,
            span,
            ..
        } => {
            let value = std::mem::replace(value.as_mut(), Expr::Null);
            let lowered = resolve_convert(
                *ok,
                value,
                ResultConvertSlots {
                    value: *value_slot,
                    ok: *ok_binding,
                    err: *err_binding,
                },
                *span,
                expected,
                env,
            )?;
            *expr = lowered;
            Ok(())
        }
        Expr::OptionMethod {
            method,
            receiver,
            argument,
            slots,
            span,
            ..
        } => {
            let receiver = std::mem::replace(receiver.as_mut(), Expr::Null);
            let argument = std::mem::replace(argument.as_mut(), Expr::Null);
            let lowered =
                resolve_option_method(*method, receiver, argument, *slots, *span, expected, env)?;
            *expr = lowered;
            Ok(())
        }
        Expr::ResultMethod {
            method,
            receiver,
            argument,
            slots,
            span,
            semantic_id,
        } => {
            let receiver = std::mem::replace(receiver.as_mut(), Expr::Null);
            let argument = std::mem::replace(argument.as_mut(), Expr::Null);
            let lowered = resolve_method(
                *method,
                receiver,
                argument,
                *slots,
                *span,
                *semantic_id,
                expected,
                env,
            )?;
            *expr = lowered;
            // The lowered branch already resolved its receiver, callback and
            // arm payloads exactly once; re-walking the same tree would
            // re-resolve nested closure bodies without their contextual
            // callable schema.
            Ok(())
        }
        Expr::ResultTry {
            value,
            operand_schema,
            return_schema,
            span,
            ..
        } => resolve_try(value, operand_schema, return_schema, *span, env),
        Expr::Block { stmts, expr } => {
            resolve_stmts(stmts, expected.cloned(), env)?;
            resolve_expr(expr, expected, env)
        }
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => {
            resolve_expr(condition, Some(&TypeSchema::Bool), env)?;
            resolve_expr(then_expr, expected, env)?;
            resolve_expr(else_expr, expected, env)
        }
        Expr::Match {
            value,
            arms,
            default,
            ..
        } => {
            resolve_expr(value, None, env)?;
            for (_, arm) in arms {
                resolve_expr(arm, expected, env)?;
            }
            resolve_expr(default, expected, env)
        }
        Expr::OptionalGet { container, key, .. } => {
            resolve_expr(container, None, env)?;
            resolve_expr(key, None, env)
        }
        Expr::OptionUnwrapOr {
            value, fallback, ..
        } => {
            resolve_expr(value, None, env)?;
            resolve_expr(fallback, expected, env)
        }
        Expr::Call(index, type_args, args, resolution, _) => {
            let expected_args = resolution.as_ref().map(|resolved| {
                resolved
                    .params
                    .iter()
                    .map(|param| Some(param.schema.clone()))
                    .collect::<Vec<_>>()
            });
            let expected_args = expected_args
                .or_else(|| {
                    super::typing::argument_schemas_for_call(
                        &env.function_list,
                        &env.function_impls,
                        &env.struct_schemas,
                        *index,
                        type_args,
                    )
                })
                .or_else(|| {
                    super::typing::expected_container_argument_schemas(
                        &env.function_list,
                        &env.function_impls,
                        &env.struct_schemas,
                        *index,
                        args,
                        expected,
                    )
                });
            for (offset, arg) in args.iter_mut().enumerate() {
                let expected_arg = expected_args
                    .as_ref()
                    .and_then(|schemas| schemas.get(offset))
                    .and_then(|schema| schema.as_ref());
                resolve_expr(arg, expected_arg, env)?;
            }
            Ok(())
        }
        Expr::LocalCall(slot, _, args, _) => {
            let params = env.slots.get(slot).and_then(|schema| match schema {
                TypeSchema::Callable { params, .. } => Some(params.clone()),
                _ => None,
            });
            for (offset, arg) in args.iter_mut().enumerate() {
                let expected_arg = params.as_ref().and_then(|schemas| schemas.get(offset));
                resolve_expr(arg, expected_arg, env)?;
            }
            Ok(())
        }
        Expr::ModuleCall(symbol, type_args, args, _) => {
            let expected_args = env
                .function_list
                .iter()
                .find(|function| function.symbol.as_ref() == Some(symbol))
                .and_then(|function| {
                    super::typing::argument_schemas_for_call(
                        &env.function_list,
                        &env.function_impls,
                        &env.struct_schemas,
                        function.index,
                        type_args,
                    )
                });
            for (offset, arg) in args.iter_mut().enumerate() {
                let expected_arg = expected_args
                    .as_ref()
                    .and_then(|schemas| schemas.get(offset))
                    .and_then(|schema| schema.as_ref());
                resolve_expr(arg, expected_arg, env)?;
            }
            Ok(())
        }
        Expr::Closure(closure) => resolve_closure(closure, expected, env),
        Expr::ClosureCall(closure, args) => {
            resolve_closure(closure, expected, env)?;
            for arg in args.iter_mut() {
                resolve_expr(arg, None, env)?;
            }
            Ok(())
        }
        Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs)
        | Expr::Div(lhs, rhs)
        | Expr::Mod(lhs, rhs)
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::Eq(lhs, rhs)
        | Expr::Lt(lhs, rhs)
        | Expr::Gt(lhs, rhs) => {
            resolve_expr(lhs, None, env)?;
            resolve_expr(rhs, None, env)
        }
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => resolve_expr(inner, None, env),
        Expr::FunctionRef(index, _) => {
            let sources = function_capture_targets(*index, env);
            mark_env_volatile_sources(env, sources);
            Ok(())
        }
        Expr::OptionConstruct {
            some,
            payload,
            option_schema,
            ..
        } => {
            let declared = match expected {
                Some(schema @ TypeSchema::Option(inner)) => Some((schema.clone(), inner.as_ref())),
                _ => None,
            };
            if let Some(payload) = payload {
                let inner = declared.as_ref().and_then(|(_, inner)| {
                    (!matches!(inner, TypeSchema::Unknown)).then_some(*inner)
                });
                resolve_expr(payload, if *some { inner } else { None }, env)?;
            }
            if let Some((schema, inner)) = declared
                && !matches!(inner, TypeSchema::Unknown)
                && matches!(option_schema, TypeSchema::Unknown)
            {
                // Seed the logical Option schema from the surrounding Result
                // payload expectation so payload validation can compare it
                // before the standalone Option resolver runs.
                *option_schema = schema;
            }
            Ok(())
        }
        Expr::OptionMatch {
            value,
            some_binding,
            some_expr,
            none_expr,
            ..
        } => {
            resolve_expr(value, None, env)?;
            let schema = authoritative_schema(value, env);
            let inner = match &schema {
                Some(TypeSchema::Option(inner)) => Some(inner.as_ref().clone()),
                _ => None,
            };
            let saved = env.slots.clone();
            if let (Some(slot), Some(inner)) = (*some_binding, inner) {
                env.slots.insert(slot, inner);
            }
            resolve_expr(some_expr, expected, env)?;
            env.slots = saved;
            resolve_expr(none_expr, expected, env)
        }
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_)
        | Expr::ModuleFunctionRef(_, _)
        | Expr::UnresolvedFunctionRef { .. }
        | Expr::Var(_)
        | Expr::MoveVar(_)
        | Expr::MoveField { .. }
        | Expr::MoveIndex { .. } => Ok(()),
    }
}

/// Resolve a structured Result combinator method into ordinary typed IR.
///
/// The receiver is evaluated once and then the callback/fallback argument is
/// evaluated once, both before the branch is selected. The selected branch
/// reuses [`Expr::ResultMatch`] payload binding plus a typed
/// `Call`/`LocalCall`; `unwrap_or` keeps the eager fallback value in a hidden
/// local and only projects it from the Err arm, while `unwrap_or_else` calls
/// the callback lazily from the Err arm.
#[allow(clippy::too_many_arguments)]
fn resolve_method(
    method: ResultMethod,
    mut receiver: Expr,
    mut argument: Expr,
    slots: ResultMethodSlots,
    span: Span,
    semantic_id: Option<SemanticNodeId>,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<Expr, CompileError> {
    let annotated = match expected {
        None | Some(TypeSchema::Unknown) => None,
        Some(schema) => Some(schema.clone()),
    };
    // Shared combinator names are owned by the receiver's logical type. Peek
    // the receiver schema before applying a Result-only contextual hint so a
    // bare `None.unwrap_or(...)` is never typed as a Result constructor.
    if let Some(option_method) = method.as_option_method() {
        let static_schema = authoritative_schema(&receiver, env);
        let syntactic_option = matches!(
            receiver,
            Expr::OptionConstruct { .. } | Expr::OptionMatch { .. } | Expr::OptionMethod { .. }
        );
        if matches!(static_schema, Some(TypeSchema::Option(_)))
            || (static_schema.is_none() && syntactic_option)
        {
            return resolve_option_method(
                option_method,
                receiver,
                argument,
                OptionMethodSlots {
                    receiver: slots.receiver,
                    argument: slots.argument,
                    some_binding: slots.ok_binding,
                },
                span,
                expected,
                env,
            );
        }
    }
    // Propagate the one Result branch the method keeps into the receiver so
    // unannotated chains such as `value.map(..).map_err(..).and_then(..)` can
    // still type callback constructors from the head annotation. A branch the
    // method replaces or leaves free is not constrained.
    let receiver_hint = combinator_receiver_hint(method, annotated.as_ref(), expected);
    resolve_expr(&mut receiver, receiver_hint.as_ref(), env)?;
    let receiver_schema = authoritative_schema(&receiver, env);
    let result_schema = match receiver_schema {
        Some(schema @ TypeSchema::Result { .. }) => schema,
        Some(TypeSchema::Option(_)) => {
            // A receiver whose schema only became visible after resolution is
            // still owned by the logical Option lowering. `map_err` stays
            // Result-only.
            if let Some(option_method) = method.as_option_method() {
                return resolve_option_method(
                    option_method,
                    receiver,
                    argument,
                    OptionMethodSlots {
                        receiver: slots.receiver,
                        argument: slots.argument,
                        some_binding: slots.ok_binding,
                    },
                    span,
                    expected,
                    env,
                );
            }
            return Err(result_error(
                span,
                format!(
                    ".{} requires a Result<T, E> receiver, found a logical Option<T>",
                    method.name()
                ),
            ));
        }
        other => {
            // `.unwrap_or(...)` keeps the pre-existing nullable lowering for
            // every non-Result receiver; the Result methods are new syntax and
            // require an actual Result receiver.
            if method.retains_option_lowering_on_non_result() {
                resolve_expr(&mut argument, expected, env)?;
                return Ok(Expr::OptionUnwrapOr {
                    value: Box::new(receiver),
                    value_slot: slots.receiver,
                    fallback: Box::new(argument),
                    semantic_id,
                });
            }
            let found = other
                .as_ref()
                .map(render_schema)
                .unwrap_or_else(|| "an untyped value".to_string());
            return Err(result_error(
                span,
                format!(
                    ".{} requires a Result<T, E> receiver, found {}",
                    method.name(),
                    found
                ),
            ));
        }
    };
    let (ok_schema, err_schema) = branch_schemas(&result_schema).expect("driver matched Result");
    // Only the methods that keep an outer `Result` return enforce the
    // surrounding annotation as a `Result`. `unwrap_or(T) -> T` and
    // `unwrap_or_else((E) -> T) -> T` use the annotation as the payload type;
    // their fallback/callback results are checked against the receiver's
    // payload below instead.
    let annotated_result = match method {
        ResultMethod::Map | ResultMethod::MapErr | ResultMethod::AndThen | ResultMethod::OrElse => {
            match &annotated {
                Some(schema @ TypeSchema::Result { .. }) if !schema_contains_unknown(schema) => {
                    Some(schema.clone())
                }
                Some(TypeSchema::Result { .. }) | None => None,
                Some(other) => {
                    return Err(result_error(
                        span,
                        format!(
                            ".{} produces a Result value, not {}",
                            method.name(),
                            render_schema(other)
                        ),
                    ));
                }
            }
        }
        ResultMethod::UnwrapOr | ResultMethod::UnwrapOrElse => None,
    };

    match method {
        ResultMethod::UnwrapOr => {
            resolve_expr(&mut argument, Some(&ok_schema), env)?;
            let fallback_schema = authoritative_schema(&argument, env).ok_or_else(|| {
                result_error(
                    span,
                    ".unwrap_or fallback must have a concrete compile-time type".to_string(),
                )
            })?;
            require_method_schema(env, &ok_schema, &fallback_schema, span, method, "fallback")?;
            if ok_schema.contains_resource_with_named_types(&env.struct_schemas) {
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or on Result<{}, {}> cannot discard an eager fallback owner: the unselected Ok branch has no destination for resource-typed fallback value {}",
                        render_schema(&ok_schema),
                        render_schema(&err_schema),
                        render_schema(&fallback_schema)
                    ),
                ));
            }
            // The selected Err branch has no binding to receive the error
            // payload: the lowering extracts it and pops it. A resource-typed
            // error owner therefore has no destination on that side, exactly
            // like the eager fallback above. Reject the composition statically
            // instead of deferring the owner to VM teardown.
            if err_schema.contains_resource_with_named_types(&env.struct_schemas) {
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or on Result<{}, {}> cannot discard the selected Err payload owner: the Err branch has no destination for resource-typed error value {}",
                        render_schema(&ok_schema),
                        render_schema(&err_schema),
                        render_schema(&err_schema)
                    ),
                ));
            }
            // A generic parameter is not proven resource-free at this
            // definition: a later instantiation can bind it to a resource
            // type, and both the eager fallback and the selected Err payload
            // would be discarded without an owner destination. Reject the
            // unresolved branch instead of guessing from the generic body.
            if schema_contains_generic_param(&ok_schema)
                || schema_contains_generic_param(&err_schema)
            {
                let owner = if schema_contains_generic_param(&err_schema) {
                    format!("selected Err payload ({})", render_schema(&err_schema))
                } else {
                    format!(
                        "eager fallback against the Ok payload ({})",
                        render_schema(&ok_schema)
                    )
                };
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or on Result<{}, {}> cannot discard the {} owner: its branch contains an unresolved generic parameter that may be instantiated with a resource; use a concrete Result type or preserve the payload explicitly",
                        render_schema(&ok_schema),
                        render_schema(&err_schema),
                        owner
                    ),
                ));
            }
            let mut contextual = ok_schema.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                require_method_schema(env, annotated, &fallback_schema, span, method, "fallback")?;
                require_method_schema(env, annotated, &ok_schema, span, method, "result")?;
                contextual = annotated.clone();
            }
            require_materialized_context_result(
                &argument,
                &contextual,
                span,
                method.name(),
                "fallback",
                env,
            )?;
            let fallback_schema = retain_contextual_eager_schema(fallback_schema, &contextual);
            reject_resource_capturing_closure(&argument, &fallback_schema, span, method, env)?;
            env.slots.insert(slots.receiver, result_schema.clone());
            env.slots.insert(slots.argument, fallback_schema.clone());
            env.slots.insert(slots.ok_binding, ok_schema.clone());
            let mut branch = Expr::ResultMatch {
                value: Box::new(Expr::Var(slots.receiver)),
                value_slot: slots.receiver,
                ok_binding: Some(slots.ok_binding),
                ok_expr: Box::new(Expr::Var(slots.ok_binding)),
                err_binding: None,
                err_expr: Box::new(Expr::Var(slots.argument)),
                scrutinee_schema: result_schema.clone(),
                span,
                semantic_id: None,
            };
            resolve_lowered_result_match(&mut branch, expected, env)?;
            let lowered = bind_method_evaluations(
                &slots,
                receiver,
                argument,
                result_schema,
                fallback_schema,
                branch,
            );
            return Ok(lowered);
        }
        ResultMethod::UnwrapOrElse => {
            let hint = annotated.clone().unwrap_or(TypeSchema::Unknown);
            let callback_context = annotated
                .as_ref()
                .filter(|schema| !schema_contains_unknown(schema))
                .unwrap_or(&ok_schema);
            let callback_hint = TypeSchema::Callable {
                params: vec![err_schema.clone()],
                result: Box::new(hint),
            };
            resolve_expr(&mut argument, Some(&callback_hint), env)?;
            let callback_schema = method_callback_schema(
                &argument,
                &err_schema,
                Some(callback_context),
                span,
                method,
                env,
            )?;
            let TypeSchema::Callable { params, .. } = &callback_schema else {
                unreachable!("method_callback_schema returns a Callable");
            };
            if params.len() != 1 {
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or_else callback must take exactly one error argument, found {}",
                        params.len()
                    ),
                ));
            }
            require_method_schema(
                env,
                &err_schema,
                &params[0],
                span,
                method,
                "callback parameter",
            )?;
            let returned = callback_result_schema(&callback_schema);
            require_concrete_schema(&returned, span, method, "callback return")?;
            require_method_schema(env, &ok_schema, &returned, span, method, "callback result")?;
            let mut contextual = ok_schema.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                require_method_schema(env, annotated, &ok_schema, span, method, "result")?;
                require_method_schema(env, annotated, &returned, span, method, "callback result")?;
                contextual = annotated.clone();
            }
            let callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &contextual,
                span,
                method.name(),
                env,
            )?;
            reject_resource_capturing_closure(&argument, &callback_schema, span, method, env)?;
            env.slots.insert(slots.receiver, result_schema.clone());
            env.slots.insert(slots.argument, callback_schema.clone());
            env.slots.insert(slots.ok_binding, ok_schema.clone());
            if let Some(err_binding) = slots.err_binding {
                env.slots.insert(err_binding, err_schema.clone());
            }
            let mut branch = Expr::ResultMatch {
                value: Box::new(Expr::Var(slots.receiver)),
                value_slot: slots.receiver,
                ok_binding: Some(slots.ok_binding),
                ok_expr: Box::new(Expr::Var(slots.ok_binding)),
                err_binding: slots.err_binding,
                err_expr: Box::new(Expr::LocalCall(
                    slots.argument,
                    Vec::new(),
                    vec![Expr::Var(expect_error_binding(&slots))],
                    None,
                )),
                scrutinee_schema: result_schema.clone(),
                span,
                semantic_id: None,
            };
            resolve_lowered_result_match(&mut branch, expected, env)?;
            let lowered = bind_method_evaluations(
                &slots,
                receiver,
                argument,
                result_schema,
                callback_schema,
                branch,
            );
            return Ok(lowered);
        }
        ResultMethod::Map | ResultMethod::MapErr | ResultMethod::AndThen | ResultMethod::OrElse => {
        }
    }

    let annotated_branches = annotated_result.as_ref().and_then(branch_schemas);
    let (param, callback_result_hint, callback_context) = match method {
        ResultMethod::Map => {
            let annotated_ok = annotated_branches.as_ref().map(|(ok, _)| ok.clone());
            (ok_schema.clone(), annotated_ok.clone(), annotated_ok)
        }
        ResultMethod::MapErr => {
            let annotated_err = annotated_branches.as_ref().map(|(_, err)| err.clone());
            (err_schema.clone(), annotated_err.clone(), annotated_err)
        }
        ResultMethod::AndThen => (
            ok_schema.clone(),
            // and_then keeps the receiver's error type, so the callback's
            // Result error branch is always known even without an annotation.
            Some(TypeSchema::Result {
                ok: Box::new(
                    annotated_branches
                        .as_ref()
                        .map(|(ok, _)| ok.clone())
                        .unwrap_or(TypeSchema::Unknown),
                ),
                err: Box::new(err_schema.clone()),
            }),
            annotated_branches
                .as_ref()
                .map(|(ok, _)| TypeSchema::Result {
                    ok: Box::new(ok.clone()),
                    err: Box::new(err_schema.clone()),
                }),
        ),
        ResultMethod::OrElse => (
            err_schema.clone(),
            // or_else keeps the receiver's success type, so the callback's
            // Result success branch is always known even without an annotation.
            Some(TypeSchema::Result {
                ok: Box::new(ok_schema.clone()),
                err: Box::new(
                    annotated_branches
                        .as_ref()
                        .map(|(_, err)| err.clone())
                        .unwrap_or(TypeSchema::Unknown),
                ),
            }),
            annotated_branches
                .as_ref()
                .map(|(_, err)| TypeSchema::Result {
                    ok: Box::new(ok_schema.clone()),
                    err: Box::new(err.clone()),
                }),
        ),
        ResultMethod::UnwrapOr | ResultMethod::UnwrapOrElse => unreachable!("handled above"),
    };
    let callback_hint = TypeSchema::Callable {
        params: vec![param.clone()],
        result: Box::new(callback_result_hint.unwrap_or(TypeSchema::Unknown)),
    };
    resolve_expr(&mut argument, Some(&callback_hint), env)?;
    let mut callback_schema = method_callback_schema(
        &argument,
        &param,
        callback_context.as_ref(),
        span,
        method,
        env,
    )?;
    let TypeSchema::Callable { params, .. } = &callback_schema else {
        unreachable!("method_callback_schema returns a Callable");
    };
    if params.len() != 1 {
        return Err(result_error(
            span,
            format!(
                ".{} callback must take exactly one argument, found {}",
                method.name(),
                params.len()
            ),
        ));
    }
    require_method_schema(env, &param, &params[0], span, method, "callback parameter")?;
    require_concrete_schema(
        &callback_result_schema(&callback_schema),
        span,
        method,
        "callback return",
    )?;
    let inferred_result = callback_result_schema(&callback_schema);
    reject_resource_capturing_closure(&argument, &callback_schema, span, method, env)?;

    let (ok_expr, err_expr) = match method {
        ResultMethod::Map => {
            let mut output_ok = inferred_result.clone();
            if let Some(annotated_result) = &annotated_result {
                let (annotated_ok, _) =
                    branch_schemas(annotated_result).expect("matched Result annotation");
                require_method_schema(
                    env,
                    &annotated_ok,
                    &inferred_result,
                    span,
                    method,
                    "result",
                )?;
                callback_schema = retain_contextual_callback_result_for_expr(
                    &argument,
                    callback_schema,
                    &annotated_ok,
                    span,
                    method.name(),
                    env,
                )?;
                output_ok = callback_result_schema(&callback_schema);
            }
            let output = TypeSchema::Result {
                ok: Box::new(output_ok),
                err: Box::new(err_schema.clone()),
            };
            let ok_expr = result_construct(
                true,
                Expr::LocalCall(
                    slots.argument,
                    Vec::new(),
                    vec![Expr::Var(expect_ok_binding(&slots))],
                    None,
                ),
                &output,
                span,
            );
            let err_expr = result_construct(
                false,
                Expr::Var(expect_error_binding(&slots)),
                &output,
                span,
            );
            (ok_expr, err_expr)
        }
        ResultMethod::MapErr => {
            let mut output_err = inferred_result.clone();
            if let Some(annotated_result) = &annotated_result {
                let (_, annotated_err) =
                    branch_schemas(annotated_result).expect("matched Result annotation");
                require_method_schema(
                    env,
                    &annotated_err,
                    &inferred_result,
                    span,
                    method,
                    "result",
                )?;
                callback_schema = retain_contextual_callback_result_for_expr(
                    &argument,
                    callback_schema,
                    &annotated_err,
                    span,
                    method.name(),
                    env,
                )?;
                output_err = callback_result_schema(&callback_schema);
            }
            let output = TypeSchema::Result {
                ok: Box::new(ok_schema.clone()),
                err: Box::new(output_err),
            };
            let ok_expr =
                result_construct(true, Expr::Var(expect_ok_binding(&slots)), &output, span);
            let err_expr = result_construct(
                false,
                Expr::LocalCall(
                    slots.argument,
                    Vec::new(),
                    vec![Expr::Var(expect_error_binding(&slots))],
                    None,
                ),
                &output,
                span,
            );
            (ok_expr, err_expr)
        }
        ResultMethod::AndThen => {
            let TypeSchema::Result {
                ok: inferred_ok,
                err: callback_err,
            } = &inferred_result
            else {
                return Err(result_error(
                    span,
                    format!(
                        ".and_then callback must return Result<U, E>, found {}",
                        render_schema(&inferred_result)
                    ),
                ));
            };
            let inferred_ok = inferred_ok.as_ref().clone();
            require_concrete_schema(&inferred_ok, span, method, "callback success type")?;
            let callback_err = callback_err.as_ref().clone();
            require_method_schema(
                env,
                &err_schema,
                &callback_err,
                span,
                method,
                "callback error type",
            )?;
            let mut contextual_ok = inferred_ok;
            if let Some(annotated_result) = &annotated_result {
                let (annotated_ok, annotated_err) =
                    branch_schemas(annotated_result).expect("matched Result annotation");
                require_method_schema(env, &annotated_ok, &contextual_ok, span, method, "result")?;
                require_method_schema(
                    env,
                    &annotated_err,
                    &err_schema,
                    span,
                    method,
                    "result error type",
                )?;
                contextual_ok = annotated_ok;
            }
            let callback_context = TypeSchema::Result {
                ok: Box::new(contextual_ok.clone()),
                err: Box::new(err_schema.clone()),
            };
            callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &callback_context,
                span,
                method.name(),
                env,
            )?;
            let output_ok = contextual_ok;
            let output = TypeSchema::Result {
                ok: Box::new(output_ok),
                err: Box::new(err_schema.clone()),
            };
            let ok_expr = Expr::LocalCall(
                slots.argument,
                Vec::new(),
                vec![Expr::Var(expect_ok_binding(&slots))],
                None,
            );
            let err_expr = result_construct(
                false,
                Expr::Var(expect_error_binding(&slots)),
                &output,
                span,
            );
            (ok_expr, err_expr)
        }
        ResultMethod::OrElse => {
            let TypeSchema::Result {
                ok: callback_ok,
                err: output_err,
            } = &inferred_result
            else {
                return Err(result_error(
                    span,
                    format!(
                        ".or_else callback must return Result<T, F>, found {}",
                        render_schema(&inferred_result)
                    ),
                ));
            };
            let callback_ok = callback_ok.as_ref().clone();
            let output_err = output_err.as_ref().clone();
            require_concrete_schema(&output_err, span, method, "callback error type")?;
            require_method_schema(
                env,
                &ok_schema,
                &callback_ok,
                span,
                method,
                "callback success type",
            )?;
            if let Some(annotated_result) = &annotated_result {
                let (annotated_ok, annotated_err) =
                    branch_schemas(annotated_result).expect("matched Result annotation");
                require_method_schema(env, &annotated_ok, &ok_schema, span, method, "result")?;
                require_method_schema(
                    env,
                    &annotated_err,
                    &output_err,
                    span,
                    method,
                    "result error type",
                )?;
            }
            let callback_context = TypeSchema::Result {
                ok: Box::new(ok_schema.clone()),
                err: Box::new(output_err.clone()),
            };
            callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &callback_context,
                span,
                method.name(),
                env,
            )?;
            let output = TypeSchema::Result {
                ok: Box::new(ok_schema.clone()),
                err: Box::new(output_err),
            };
            let ok_expr =
                result_construct(true, Expr::Var(expect_ok_binding(&slots)), &output, span);
            let err_expr = Expr::LocalCall(
                slots.argument,
                Vec::new(),
                vec![Expr::Var(expect_error_binding(&slots))],
                None,
            );
            (ok_expr, err_expr)
        }
        ResultMethod::UnwrapOr | ResultMethod::UnwrapOrElse => unreachable!("handled above"),
    };

    env.slots.insert(slots.receiver, result_schema.clone());
    env.slots.insert(slots.argument, callback_schema.clone());
    env.slots.insert(slots.ok_binding, ok_schema);
    if let Some(err_binding) = slots.err_binding {
        env.slots.insert(err_binding, err_schema);
    }
    let mut branch = Expr::ResultMatch {
        value: Box::new(Expr::Var(slots.receiver)),
        value_slot: slots.receiver,
        ok_binding: Some(slots.ok_binding),
        ok_expr: Box::new(ok_expr),
        err_binding: slots.err_binding,
        err_expr: Box::new(err_expr),
        scrutinee_schema: result_schema.clone(),
        span,
        semantic_id: None,
    };
    resolve_lowered_result_match(&mut branch, expected, env)?;
    let lowered = bind_method_evaluations(
        &slots,
        receiver,
        argument,
        result_schema,
        callback_schema,
        branch,
    );
    Ok(lowered)
}

#[derive(Clone, Copy)]
struct ResultConvertSlots {
    value: LocalSlot,
    ok: LocalSlot,
    err: LocalSlot,
}

/// Lower `Result<T, E>.ok()` / `.err()` into an ordinary typed Result match
/// whose arms construct the logical Option result. The unselected branch
/// discards its payload, so a resource-bearing or unresolved-generic branch
/// has no legitimate destination and is rejected statically.
fn resolve_convert(
    ok: bool,
    mut value: Expr,
    slots: ResultConvertSlots,
    span: Span,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<Expr, CompileError> {
    resolve_expr(&mut value, None, env)?;
    let schema = authoritative_schema(&value, env).ok_or_else(|| {
        result_error(
            span,
            format!(
                ".{} requires a Result<T, E> receiver, found an untyped value",
                if ok { "ok" } else { "err" }
            ),
        )
    })?;
    let TypeSchema::Result {
        ok: ok_schema,
        err: err_schema,
    } = &schema
    else {
        return Err(result_error(
            span,
            format!(
                ".{} requires a Result<T, E> receiver, found {}",
                if ok { "ok" } else { "err" },
                render_schema(&schema)
            ),
        ));
    };
    let ok_schema = ok_schema.as_ref().clone();
    let err_schema = err_schema.as_ref().clone();
    let selected = if ok {
        ok_schema.clone()
    } else {
        err_schema.clone()
    };
    let discarded_name = if ok { "Err" } else { "Ok" };
    let discarded = if ok {
        err_schema.clone()
    } else {
        ok_schema.clone()
    };
    if discarded.contains_resource_with_named_types(&env.struct_schemas) {
        return Err(result_error(
            span,
            format!(
                ".{} on Result<{}, {}> cannot discard the selected {} payload owner: the unselected branch has no destination for resource-typed value {}",
                if ok { "ok" } else { "err" },
                render_schema(&ok_schema),
                render_schema(&err_schema),
                discarded_name,
                render_schema(&discarded)
            ),
        ));
    }
    // A generic parameter is not proven resource-free at this definition:
    // a later instantiation can bind it to a resource type and the unselected
    // branch would drop that owner.
    if schema_contains_generic_param(&discarded) {
        return Err(result_error(
            span,
            format!(
                ".{} on Result<{}, {}> cannot discard the selected {} payload owner: it contains an unresolved generic parameter that may be instantiated with a resource",
                if ok { "ok" } else { "err" },
                render_schema(&ok_schema),
                render_schema(&err_schema),
                discarded_name
            ),
        ));
    }
    let output = TypeSchema::Option(Box::new(selected.clone()));
    if let Some(annotated) = expected
        && !schema_contains_unknown(annotated)
    {
        let TypeSchema::Option(annotated_inner) = annotated else {
            return Err(result_error(
                span,
                format!(
                    ".{} produces a logical Option value, not {}",
                    if ok { "ok" } else { "err" },
                    render_schema(annotated)
                ),
            ));
        };
        if !matches!(annotated_inner.as_ref(), TypeSchema::Unknown) {
            require_method_schema_named(
                env,
                annotated_inner,
                &selected,
                span,
                if ok { "ok" } else { "err" },
                "result payload",
            )?;
        }
    }
    env.slots.insert(slots.value, schema.clone());
    env.slots.insert(slots.ok, ok_schema.clone());
    env.slots.insert(slots.err, err_schema);
    let selected_construct = |payload: Expr| Expr::OptionConstruct {
        some: true,
        payload: Some(Box::new(payload)),
        option_schema: output.clone(),
        span,
        semantic_id: None,
    };
    let none_construct = || Expr::OptionConstruct {
        some: false,
        payload: None,
        option_schema: output.clone(),
        span,
        semantic_id: None,
    };
    let (ok_expr, err_expr) = if ok {
        (selected_construct(Expr::Var(slots.ok)), none_construct())
    } else {
        (none_construct(), selected_construct(Expr::Var(slots.err)))
    };
    let mut branch = Expr::ResultMatch {
        value: Box::new(value),
        value_slot: slots.value,
        ok_binding: Some(slots.ok),
        ok_expr: Box::new(ok_expr),
        err_binding: Some(slots.err),
        err_expr: Box::new(err_expr),
        scrutinee_schema: schema,
        span,
        semantic_id: None,
    };
    resolve_lowered_result_match(&mut branch, expected, env)?;
    Ok(branch)
}

/// The partial logical `Option` expectation propagated into a method receiver.
/// Only methods whose output reveals the receiver payload constrain it; a
/// method that replaces the payload (`map`, `and_then`) does not invent one.
fn option_method_receiver_hint(
    method: OptionMethod,
    annotated: Option<&TypeSchema>,
) -> Option<TypeSchema> {
    let known = |schema: &TypeSchema| !matches!(schema, TypeSchema::Unknown);
    match method {
        OptionMethod::Map | OptionMethod::AndThen => None,
        OptionMethod::OrElse => annotated.and_then(|schema| match schema {
            TypeSchema::Option(inner) if known(inner) => Some(schema.clone()),
            _ => None,
        }),
        OptionMethod::UnwrapOr | OptionMethod::UnwrapOrElse => annotated
            .filter(|schema| known(schema))
            .map(|schema| TypeSchema::Option(Box::new(schema.clone()))),
        OptionMethod::OkOr | OptionMethod::OkOrElse => annotated.and_then(|schema| {
            let TypeSchema::Result { ok, .. } = schema else {
                return None;
            };
            known(ok).then(|| TypeSchema::Option(ok.clone()))
        }),
    }
}

fn option_authoritative_schema(expr: &Expr, env: &Env) -> Option<TypeSchema> {
    authoritative_schema(expr, env)
}

/// Resolve one Option combinator/conversion into an ordinary typed Option
/// match. The receiver and the callback/fallback argument are evaluated once
/// each, in source order, through parser-assigned hidden locals. Eager
/// arguments (`unwrap_or`, `ok_or`) are evaluated on both branches; callable
/// bodies run only on the selected branch.
fn resolve_option_method(
    method: OptionMethod,
    mut receiver: Expr,
    mut argument: Expr,
    slots: OptionMethodSlots,
    span: Span,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<Expr, CompileError> {
    let method_name = method.name();
    let annotated = match expected {
        None | Some(TypeSchema::Unknown) => None,
        Some(schema) => Some(schema.clone()),
    };
    let receiver_hint = option_method_receiver_hint(method, annotated.as_ref());
    resolve_expr(&mut receiver, receiver_hint.as_ref(), env)?;
    let receiver_schema = option_authoritative_schema(&receiver, env).ok_or_else(|| {
        result_error(
            span,
            format!(
                ".{} requires a logical Option<T> receiver, found an untyped value",
                method_name
            ),
        )
    })?;
    let TypeSchema::Option(inner) = &receiver_schema else {
        return Err(result_error(
            span,
            format!(
                ".{} requires a logical Option<T> receiver, found {}",
                method_name,
                super::result::render_schema(&receiver_schema)
            ),
        ));
    };
    let inner = inner.as_ref().clone();
    if matches!(inner, TypeSchema::Unknown) {
        return Err(result_error(
            span,
            format!(
                ".{} receiver payload type is unresolved; annotate Option<T>",
                method_name
            ),
        ));
    }

    let (argument_schema, mut some_expr, mut none_expr) = match method {
        OptionMethod::Map => {
            let annotated_payload = annotated.as_ref().and_then(|schema| match schema {
                TypeSchema::Option(inner) if !matches!(inner.as_ref(), TypeSchema::Unknown) => {
                    Some(inner.as_ref().clone())
                }
                _ => None,
            });
            let callback_result_hint = annotated_payload.clone().unwrap_or(TypeSchema::Unknown);
            let mut callback_schema = option_callback_schema(
                &mut argument,
                vec![inner.clone()],
                callback_result_hint,
                annotated_payload.as_ref(),
                span,
                method_name,
                env,
            )?;
            let inferred_payload = callback_result_schema(&callback_schema);
            if let Some(annotated) = &annotated {
                let TypeSchema::Option(annotated_inner) = annotated else {
                    return Err(result_error(
                        span,
                        format!(
                            ".map produces a logical Option value, not {}",
                            super::result::render_schema(annotated)
                        ),
                    ));
                };
                if !matches!(annotated_inner.as_ref(), TypeSchema::Unknown) {
                    super::result::require_method_schema_named(
                        env,
                        annotated_inner,
                        &inferred_payload,
                        span,
                        method_name,
                        "result",
                    )?;
                    callback_schema = retain_contextual_callback_result_for_expr(
                        &argument,
                        callback_schema,
                        annotated_inner,
                        span,
                        method_name,
                        env,
                    )?;
                }
            }
            let output_payload = callback_result_schema(&callback_schema);
            let output = TypeSchema::Option(Box::new(output_payload.clone()));
            super::result::reject_resource_capturing_closure_named(
                &argument,
                &callback_schema,
                span,
                method_name,
                env,
            )?;
            (
                callback_schema,
                Expr::OptionConstruct {
                    some: true,
                    payload: Some(Box::new(Expr::LocalCall(
                        slots.argument,
                        Vec::new(),
                        vec![Expr::Var(slots.some_binding)],
                        None,
                    ))),
                    option_schema: output.clone(),
                    span,
                    semantic_id: None,
                },
                Expr::OptionConstruct {
                    some: false,
                    payload: None,
                    option_schema: output,
                    span,
                    semantic_id: None,
                },
            )
        }
        OptionMethod::AndThen => {
            let annotated_payload = annotated.as_ref().and_then(|schema| match schema {
                TypeSchema::Option(inner) if !matches!(inner.as_ref(), TypeSchema::Unknown) => {
                    Some(inner.as_ref().clone())
                }
                _ => None,
            });
            let callback_result_hint = annotated_payload
                .as_ref()
                .map(|inner| TypeSchema::Option(Box::new(inner.clone())))
                .unwrap_or(TypeSchema::Unknown);
            let callback_context = annotated_payload
                .as_ref()
                .map(|inner| TypeSchema::Option(Box::new(inner.clone())));
            let mut callback_schema = option_callback_schema(
                &mut argument,
                vec![inner.clone()],
                callback_result_hint,
                callback_context.as_ref(),
                span,
                method_name,
                env,
            )?;
            let TypeSchema::Callable { result, .. } = &callback_schema else {
                unreachable!("option_callback_schema returns a Callable");
            };
            let TypeSchema::Option(inferred_payload) = result.as_ref() else {
                return Err(result_error(
                    span,
                    format!(
                        ".and_then callback must return Option<U>, found {}",
                        super::result::render_schema(result)
                    ),
                ));
            };
            let inferred_payload = inferred_payload.as_ref().clone();
            if matches!(inferred_payload, TypeSchema::Unknown) {
                return Err(result_error(
                    span,
                    ".and_then callback Option payload is unresolved; annotate Option<U>"
                        .to_string(),
                ));
            }
            if let Some(annotated) = &annotated {
                let TypeSchema::Option(annotated_inner) = annotated else {
                    return Err(result_error(
                        span,
                        format!(
                            ".and_then produces a logical Option value, not {}",
                            super::result::render_schema(annotated)
                        ),
                    ));
                };
                if !matches!(annotated_inner.as_ref(), TypeSchema::Unknown) {
                    super::result::require_method_schema_named(
                        env,
                        annotated_inner,
                        &inferred_payload,
                        span,
                        method_name,
                        "result",
                    )?;
                    let callback_context =
                        TypeSchema::Option(Box::new((**annotated_inner).clone()));
                    callback_schema = retain_contextual_callback_result_for_expr(
                        &argument,
                        callback_schema,
                        &callback_context,
                        span,
                        method_name,
                        env,
                    )?;
                }
            }
            let TypeSchema::Option(output_payload) = callback_result_schema(&callback_schema)
            else {
                unreachable!("retained and_then callback result is Option");
            };
            let output = TypeSchema::Option(output_payload);
            super::result::reject_resource_capturing_closure_named(
                &argument,
                &callback_schema,
                span,
                method_name,
                env,
            )?;
            (
                callback_schema,
                Expr::LocalCall(
                    slots.argument,
                    Vec::new(),
                    vec![Expr::Var(slots.some_binding)],
                    None,
                ),
                Expr::OptionConstruct {
                    some: false,
                    payload: None,
                    option_schema: output,
                    span,
                    semantic_id: None,
                },
            )
        }
        OptionMethod::OrElse => {
            let mut callback_schema = option_callback_schema(
                &mut argument,
                Vec::new(),
                receiver_schema.clone(),
                Some(&receiver_schema),
                span,
                method_name,
                env,
            )?;
            let TypeSchema::Callable { result, .. } = &callback_schema else {
                unreachable!("option_callback_schema returns a Callable");
            };
            let result = result.as_ref().clone();
            let TypeSchema::Option(payload) = &result else {
                return Err(result_error(
                    span,
                    format!(
                        ".or_else callback must return Option<T>, found {}",
                        super::result::render_schema(&result)
                    ),
                ));
            };
            super::result::require_method_schema_named(
                env,
                &receiver_schema,
                &result,
                span,
                method_name,
                "callback result",
            )?;
            let mut contextual = receiver_schema.clone();
            if let Some(annotated) = &annotated {
                let TypeSchema::Option(annotated_inner) = annotated else {
                    return Err(result_error(
                        span,
                        format!(
                            ".or_else produces a logical Option value, not {}",
                            super::result::render_schema(annotated)
                        ),
                    ));
                };
                if !matches!(annotated_inner.as_ref(), TypeSchema::Unknown) {
                    super::result::require_method_schema_named(
                        env,
                        annotated_inner,
                        payload,
                        span,
                        method_name,
                        "result",
                    )?;
                    contextual = annotated.clone();
                }
            }
            callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &contextual,
                span,
                method_name,
                env,
            )?;
            super::result::reject_resource_capturing_closure_named(
                &argument,
                &callback_schema,
                span,
                method_name,
                env,
            )?;
            (
                callback_schema,
                Expr::OptionConstruct {
                    some: true,
                    payload: Some(Box::new(Expr::Var(slots.some_binding))),
                    option_schema: receiver_schema.clone(),
                    span,
                    semantic_id: None,
                },
                Expr::LocalCall(slots.argument, Vec::new(), Vec::new(), None),
            )
        }
        OptionMethod::UnwrapOr => {
            let fallback_schema = option_eager_argument(
                &mut argument,
                Some(&inner),
                span,
                method_name,
                "fallback",
                env,
            )?;
            super::result::require_method_schema_named(
                env,
                &inner,
                &fallback_schema,
                span,
                method_name,
                "fallback",
            )?;
            if inner.contains_resource_with_named_types(&env.struct_schemas) {
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or on Option<{}> cannot discard the eager fallback owner: the unselected Some branch has no destination for resource-typed fallback value {}",
                        super::result::render_schema(&inner),
                        super::result::render_schema(&fallback_schema)
                    ),
                ));
            }
            if super::result::schema_contains_generic_param(&inner) {
                return Err(result_error(
                    span,
                    format!(
                        ".unwrap_or on Option<{}> cannot discard the eager fallback owner: the payload contains an unresolved generic parameter that may be instantiated with a resource",
                        super::result::render_schema(&inner)
                    ),
                ));
            }
            let mut contextual = inner.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                super::result::require_method_schema_named(
                    env,
                    annotated,
                    &fallback_schema,
                    span,
                    method_name,
                    "fallback",
                )?;
                super::result::require_method_schema_named(
                    env,
                    annotated,
                    &inner,
                    span,
                    method_name,
                    "result",
                )?;
                contextual = annotated.clone();
            }
            require_materialized_context_result(
                &argument,
                &contextual,
                span,
                method_name,
                "fallback",
                env,
            )?;
            let fallback_schema = retain_contextual_eager_schema(fallback_schema, &contextual);
            (
                fallback_schema,
                Expr::Var(slots.some_binding),
                Expr::Var(slots.argument),
            )
        }
        OptionMethod::UnwrapOrElse => {
            let callback_result_hint = annotated.clone().unwrap_or_else(|| inner.clone());
            let callback_context = callback_result_hint.clone();
            let mut callback_schema = option_callback_schema(
                &mut argument,
                Vec::new(),
                callback_result_hint,
                Some(&callback_context),
                span,
                method_name,
                env,
            )?;
            let result = callback_result_schema(&callback_schema);
            super::result::require_method_schema_named(
                env,
                &inner,
                &result,
                span,
                method_name,
                "callback result",
            )?;
            let mut contextual = inner.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                super::result::require_method_schema_named(
                    env,
                    annotated,
                    &inner,
                    span,
                    method_name,
                    "result",
                )?;
                super::result::require_method_schema_named(
                    env,
                    annotated,
                    &result,
                    span,
                    method_name,
                    "callback result",
                )?;
                contextual = annotated.clone();
            }
            callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &contextual,
                span,
                method_name,
                env,
            )?;
            super::result::reject_resource_capturing_closure_named(
                &argument,
                &callback_schema,
                span,
                method_name,
                env,
            )?;
            (
                callback_schema,
                Expr::Var(slots.some_binding),
                Expr::LocalCall(slots.argument, Vec::new(), Vec::new(), None),
            )
        }
        OptionMethod::OkOr => {
            let err_hint = annotated.as_ref().and_then(|schema| match schema {
                TypeSchema::Result { err, .. } if !matches!(err.as_ref(), TypeSchema::Unknown) => {
                    Some(err.as_ref().clone())
                }
                _ => None,
            });
            let error_schema = option_eager_argument(
                &mut argument,
                err_hint.as_ref(),
                span,
                method_name,
                "error argument",
                env,
            )?;
            if error_schema.contains_resource_with_named_types(&env.struct_schemas) {
                return Err(result_error(
                    span,
                    format!(
                        ".ok_or on Option<{}> cannot discard the eager error owner: the unselected Some branch has no destination for resource-typed error value {}",
                        super::result::render_schema(&inner),
                        super::result::render_schema(&error_schema)
                    ),
                ));
            }
            if super::result::schema_contains_generic_param(&error_schema) {
                return Err(result_error(
                    span,
                    format!(
                        ".ok_or on Option<{}> cannot discard the eager error owner: the error type contains an unresolved generic parameter that may be instantiated with a resource",
                        super::result::render_schema(&inner)
                    ),
                ));
            }
            let mut context_err = error_schema.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                let TypeSchema::Result {
                    ok: annotated_ok,
                    err: annotated_err,
                } = annotated
                else {
                    return Err(result_error(
                        span,
                        format!(
                            ".ok_or produces Result<T, E>, not {}",
                            super::result::render_schema(annotated)
                        ),
                    ));
                };
                super::result::require_method_schema_named(
                    env,
                    annotated_ok,
                    &inner,
                    span,
                    method_name,
                    "result Ok payload",
                )?;
                super::result::require_method_schema_named(
                    env,
                    annotated_err,
                    &error_schema,
                    span,
                    method_name,
                    "result Err payload",
                )?;
                context_err = (**annotated_err).clone();
            }
            require_materialized_context_result(
                &argument,
                &context_err,
                span,
                method_name,
                "error argument",
                env,
            )?;
            let output_err = retain_contextual_eager_schema(error_schema.clone(), &context_err);
            let output = TypeSchema::Result {
                ok: Box::new(inner.clone()),
                err: Box::new(output_err.clone()),
            };
            (
                output_err,
                Expr::ResultConstruct {
                    ok: true,
                    payload: Box::new(Expr::Var(slots.some_binding)),
                    result_schema: output.clone(),
                    span,
                    semantic_id: None,
                },
                Expr::ResultConstruct {
                    ok: false,
                    payload: Box::new(Expr::Var(slots.argument)),
                    result_schema: output,
                    span,
                    semantic_id: None,
                },
            )
        }
        OptionMethod::OkOrElse => {
            let err_hint = annotated.as_ref().and_then(|schema| match schema {
                TypeSchema::Result { err, .. } if !matches!(err.as_ref(), TypeSchema::Unknown) => {
                    Some(err.as_ref().clone())
                }
                _ => None,
            });
            let callback_result_hint = err_hint.clone().unwrap_or(TypeSchema::Unknown);
            let mut callback_schema = option_callback_schema(
                &mut argument,
                Vec::new(),
                callback_result_hint,
                err_hint.as_ref(),
                span,
                method_name,
                env,
            )?;
            let error_schema = callback_result_schema(&callback_schema);
            if matches!(error_schema, TypeSchema::Unknown) {
                return Err(result_error(
                    span,
                    ".ok_or_else callback error type is unresolved; annotate Result<T, E>"
                        .to_string(),
                ));
            }
            let mut context_err = error_schema.clone();
            if let Some(annotated) = &annotated
                && !schema_contains_unknown(annotated)
            {
                let TypeSchema::Result {
                    ok: annotated_ok,
                    err: annotated_err,
                } = annotated
                else {
                    return Err(result_error(
                        span,
                        format!(
                            ".ok_or_else produces Result<T, E>, not {}",
                            super::result::render_schema(annotated)
                        ),
                    ));
                };
                super::result::require_method_schema_named(
                    env,
                    annotated_ok,
                    &inner,
                    span,
                    method_name,
                    "result Ok payload",
                )?;
                super::result::require_method_schema_named(
                    env,
                    annotated_err,
                    &error_schema,
                    span,
                    method_name,
                    "result Err payload",
                )?;
                context_err = (**annotated_err).clone();
            }
            callback_schema = retain_contextual_callback_result_for_expr(
                &argument,
                callback_schema,
                &context_err,
                span,
                method_name,
                env,
            )?;
            let output_err = callback_result_schema(&callback_schema);
            let output = TypeSchema::Result {
                ok: Box::new(inner.clone()),
                err: Box::new(output_err),
            };
            super::result::reject_resource_capturing_closure_named(
                &argument,
                &callback_schema,
                span,
                method_name,
                env,
            )?;
            (
                callback_schema,
                Expr::ResultConstruct {
                    ok: true,
                    payload: Box::new(Expr::Var(slots.some_binding)),
                    result_schema: output.clone(),
                    span,
                    semantic_id: None,
                },
                Expr::ResultConstruct {
                    ok: false,
                    payload: Box::new(Expr::LocalCall(
                        slots.argument,
                        Vec::new(),
                        Vec::new(),
                        None,
                    )),
                    result_schema: output,
                    span,
                    semantic_id: None,
                },
            )
        }
    };

    env.slots.insert(slots.receiver, receiver_schema.clone());
    env.slots.insert(slots.argument, argument_schema.clone());
    env.slots.insert(slots.some_binding, inner);
    resolve_expr(&mut some_expr, expected, env)?;
    resolve_expr(&mut none_expr, expected, env)?;
    let branch = Expr::OptionMatch {
        value: Box::new(Expr::Var(slots.receiver)),
        value_slot: slots.receiver,
        some_binding: Some(slots.some_binding),
        some_expr: Box::new(some_expr),
        none_expr: Box::new(none_expr),
        scrutinee_schema: receiver_schema.clone(),
        span,
        semantic_id: None,
    };
    Ok(Expr::Block {
        stmts: vec![
            Stmt::Let {
                index: slots.receiver,
                declared_schema: Some(receiver_schema),
                expr: receiver,
                line: 1,
            },
            Stmt::Let {
                index: slots.argument,
                declared_schema: Some(argument_schema),
                expr: argument,
                line: 1,
            },
        ],
        expr: Box::new(branch),
    })
}

fn option_eager_argument(
    argument: &mut Expr,
    expected: Option<&TypeSchema>,
    span: Span,
    method_name: &str,
    position: &str,
    env: &mut Env,
) -> Result<TypeSchema, CompileError> {
    resolve_expr(argument, expected, env)?;
    let schema = option_authoritative_schema(argument, env).ok_or_else(|| {
        result_error(
            span,
            format!(
                ".{} {} must have a concrete compile-time type",
                method_name, position
            ),
        )
    })?;
    super::result::require_concrete_schema_named(&schema, span, method_name, position)?;
    Ok(schema)
}

fn option_callback_schema(
    argument: &mut Expr,
    params: Vec<TypeSchema>,
    result_hint: TypeSchema,
    contextual_result: Option<&TypeSchema>,
    span: Span,
    method_name: &str,
    env: &mut Env,
) -> Result<TypeSchema, CompileError> {
    let hint = TypeSchema::Callable {
        params: params.clone(),
        result: Box::new(result_hint),
    };
    resolve_expr(argument, Some(&hint), env)?;
    let callback_schema = super::result::callback_schema_for_params(
        argument,
        &params,
        contextual_result,
        span,
        method_name,
        env,
    )?;
    let TypeSchema::Callable {
        params: actual_params,
        result,
    } = &callback_schema
    else {
        unreachable!("callback_schema_for_params returns a Callable");
    };
    let expected_arity = params.len();
    if actual_params.len() != expected_arity {
        return Err(result_error(
            span,
            if expected_arity == 0 {
                format!(
                    ".{} callback must take exactly zero arguments, found {}",
                    method_name,
                    actual_params.len()
                )
            } else {
                format!(
                    ".{} callback must take exactly {} argument{}, found {}",
                    method_name,
                    expected_arity,
                    if expected_arity == 1 { "" } else { "s" },
                    actual_params.len()
                )
            },
        ));
    }
    for (expected, actual) in params.iter().zip(actual_params.iter()) {
        super::result::require_method_schema_named(
            env,
            expected,
            actual,
            span,
            method_name,
            "callback parameter",
        )?;
    }
    super::result::require_concrete_schema_named(result, span, method_name, "callback return")?;
    Ok(callback_schema)
}

/// Resolve the lowered branch exactly once: it validates the typed arms and
/// payload schemas through the shared ResultMatch owner without re-walking the
/// already-resolved receiver/callback binder expressions.
fn resolve_lowered_result_match(
    branch: &mut Expr,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    let Expr::ResultMatch {
        value,
        ok_binding,
        ok_expr,
        err_binding,
        err_expr,
        scrutinee_schema,
        span,
        ..
    } = branch
    else {
        return Ok(());
    };
    resolve_match(
        value,
        *ok_binding,
        ok_expr,
        *err_binding,
        err_expr,
        scrutinee_schema,
        *span,
        expected,
        env,
    )
}

/// Sequence the receiver evaluation and then the callback/fallback evaluation
/// through parser-assigned hidden locals whose declared schemas are the
/// resolved receiver/callback types. The branch then reuses the existing
/// ResultMatch lowering. Explicit declarations keep strict typing on the
/// callback body instead of letting a closure parameter degrade to `Unknown`.
fn bind_method_evaluations(
    slots: &ResultMethodSlots,
    receiver: Expr,
    argument: Expr,
    receiver_schema: TypeSchema,
    argument_schema: TypeSchema,
    branch: Expr,
) -> Expr {
    Expr::Block {
        stmts: vec![
            Stmt::Let {
                index: slots.receiver,
                declared_schema: Some(receiver_schema),
                expr: receiver,
                line: 1,
            },
            Stmt::Let {
                index: slots.argument,
                declared_schema: Some(argument_schema),
                expr: argument,
                line: 1,
            },
        ],
        expr: Box::new(branch),
    }
}

fn expect_ok_binding(slots: &ResultMethodSlots) -> LocalSlot {
    slots.ok_binding
}

fn expect_error_binding(slots: &ResultMethodSlots) -> LocalSlot {
    slots
        .err_binding
        .expect("Result method branch requires an error binding slot")
}

fn result_construct(ok: bool, payload: Expr, result_schema: &TypeSchema, span: Span) -> Expr {
    Expr::ResultConstruct {
        ok,
        payload: Box::new(payload),
        result_schema: result_schema.clone(),
        span,
        semantic_id: None,
    }
}

fn branch_schemas(schema: &TypeSchema) -> Option<(TypeSchema, TypeSchema)> {
    match schema {
        TypeSchema::Result { ok, err } => Some(((**ok).clone(), (**err).clone())),
        _ => None,
    }
}

/// The partial Result expectation propagated into a combinator receiver.
///
/// Only the branch the outer method keeps is constrained; the branch it
/// replaces (or leaves free) stays `Unknown` so it cannot reject an
/// unrelated receiver schema. `unwrap_or`/`unwrap_or_else` constrain only the
/// payload branch.
fn combinator_receiver_hint(
    method: ResultMethod,
    annotated: Option<&TypeSchema>,
    expected: Option<&TypeSchema>,
) -> Option<TypeSchema> {
    let known = |schema: &TypeSchema| !matches!(schema, TypeSchema::Unknown);
    match method {
        ResultMethod::Map | ResultMethod::AndThen => {
            let err = annotated
                .and_then(branch_schemas)
                .map(|(_, err)| err)
                .filter(known)?;
            Some(TypeSchema::Result {
                ok: Box::new(TypeSchema::Unknown),
                err: Box::new(err),
            })
        }
        ResultMethod::MapErr | ResultMethod::OrElse => {
            let ok = annotated
                .and_then(branch_schemas)
                .map(|(ok, _)| ok)
                .filter(known)?;
            Some(TypeSchema::Result {
                ok: Box::new(ok),
                err: Box::new(TypeSchema::Unknown),
            })
        }
        ResultMethod::UnwrapOr | ResultMethod::UnwrapOrElse => {
            let payload = expected.filter(|schema| known(schema))?.clone();
            Some(TypeSchema::Result {
                ok: Box::new(payload),
                err: Box::new(TypeSchema::Unknown),
            })
        }
    }
}

fn require_concrete_schema(
    schema: &TypeSchema,
    span: Span,
    method: ResultMethod,
    position: &str,
) -> Result<(), CompileError> {
    require_concrete_schema_named(schema, span, method.name(), position)
}

fn require_concrete_schema_named(
    schema: &TypeSchema,
    span: Span,
    method_name: &str,
    position: &str,
) -> Result<(), CompileError> {
    if schema_contains_unknown(schema) {
        return Err(result_error(
            span,
            format!(
                ".{} cannot type {}: callback/fallback schema {} is unresolved",
                method_name,
                position,
                render_schema(schema)
            ),
        ));
    }
    Ok(())
}

fn schema_contains_unknown(schema: &TypeSchema) -> bool {
    match schema {
        TypeSchema::Unknown => true,
        TypeSchema::Optional(inner) | TypeSchema::Array(inner) | TypeSchema::Map(inner) => {
            schema_contains_unknown(inner)
        }
        TypeSchema::Result { ok, err } => {
            schema_contains_unknown(ok) || schema_contains_unknown(err)
        }
        TypeSchema::ArrayTuple(items) => items.iter().any(schema_contains_unknown),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().any(schema_contains_unknown) || schema_contains_unknown(rest)
        }
        TypeSchema::Object(fields) => fields.values().any(schema_contains_unknown),
        TypeSchema::Named(_, args) => args.iter().any(schema_contains_unknown),
        TypeSchema::Callable { params, result } => {
            params.iter().any(schema_contains_unknown) || schema_contains_unknown(result)
        }
        _ => false,
    }
}

/// Whether a contextual schema is fully resolved, including nested logical
/// `Option`/payload schemas. `schema_contains_unknown` intentionally keeps the
/// older `Optional` handling for Result payload checks; method lowering must
/// not store an unresolved `Option` context on a hidden argument binding.
fn method_context_schema_is_known(schema: &TypeSchema) -> bool {
    match schema {
        TypeSchema::Unknown => false,
        TypeSchema::Optional(inner)
        | TypeSchema::Option(inner)
        | TypeSchema::Array(inner)
        | TypeSchema::Map(inner) => method_context_schema_is_known(inner),
        TypeSchema::Result { ok, err } => {
            method_context_schema_is_known(ok) && method_context_schema_is_known(err)
        }
        TypeSchema::ArrayTuple(items) => items.iter().all(method_context_schema_is_known),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().all(method_context_schema_is_known)
                && method_context_schema_is_known(rest)
        }
        TypeSchema::Object(fields) => fields.values().all(method_context_schema_is_known),
        TypeSchema::Named(_, args) => args.iter().all(method_context_schema_is_known),
        TypeSchema::Callable { params, result } => {
            params.iter().all(method_context_schema_is_known)
                && method_context_schema_is_known(result)
        }
        _ => true,
    }
}

/// Whether the contextual value carries a named/object record shape whose
/// omitted logical `Option` fields need physical materialization. Scalar-only
/// contexts keep the actual inferred schema instead of relabelling, for example
/// a legacy `Optional` annotation over an `int` payload.
fn contextual_schema_carries_record(schema: &TypeSchema) -> bool {
    match schema {
        TypeSchema::Named(_, _) | TypeSchema::Object(_) => true,
        TypeSchema::Optional(inner)
        | TypeSchema::Option(inner)
        | TypeSchema::Array(inner)
        | TypeSchema::Map(inner) => contextual_schema_carries_record(inner),
        TypeSchema::Result { ok, err } => {
            contextual_schema_carries_record(ok) || contextual_schema_carries_record(err)
        }
        TypeSchema::Callable { result, .. } => contextual_schema_carries_record(result),
        TypeSchema::ArrayTuple(items) => items.iter().any(contextual_schema_carries_record),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().any(contextual_schema_carries_record)
                || contextual_schema_carries_record(rest)
        }
        _ => false,
    }
}

fn callback_result_schema(schema: &TypeSchema) -> TypeSchema {
    match schema {
        TypeSchema::Callable { result, .. } => (**result).clone(),
        _ => unreachable!("method callback schema is Callable"),
    }
}

/// Keep the already-validated contextual return schema on a method-lowered
/// callback. The inferred callback still supplies the actual parameter list and
/// arity; the closure expression retains its own captures and targets. Only the
/// checked result branch is replaced, so the hidden argument let and the
/// compiler-owned normalization walker see the instantiated named/generic
/// record the surrounding context requires instead of a present-key object.
fn retain_contextual_callback_result(
    callback_schema: TypeSchema,
    contextual: &TypeSchema,
) -> TypeSchema {
    if !method_context_schema_is_known(contextual) || !contextual_schema_carries_record(contextual)
    {
        return callback_schema;
    }
    match callback_schema {
        TypeSchema::Callable { params, .. } => TypeSchema::Callable {
            params,
            result: Box::new(contextual.clone()),
        },
        other => other,
    }
}

/// Keep the already-validated contextual payload/error schema on a
/// method-lowered eager argument binding. An unresolved or absent context
/// keeps the actual inferred schema.
fn retain_contextual_eager_schema(inferred: TypeSchema, contextual: &TypeSchema) -> TypeSchema {
    if method_context_schema_is_known(contextual) && contextual_schema_carries_record(contextual) {
        contextual.clone()
    } else {
        inferred
    }
}

/// Reject a contextual named-record label when the expression at the eager or
/// callback result position is not a construction the normalizer can
/// materialize. A typed/materialized record value has no omitted field and
/// passes; an ordinary partial map variable does not acquire the label.
fn require_materialized_context_result(
    expression: &Expr,
    expected: &TypeSchema,
    span: Span,
    method_name: &str,
    position: &str,
    env: &Env,
) -> Result<(), CompileError> {
    if !method_context_schema_is_known(expected) || !contextual_schema_carries_record(expected) {
        return Ok(());
    }
    if let Some(detail) = super::typing::omitted_option_materialization_detail_for_slots(
        &env.function_list,
        &env.function_impls,
        &env.struct_schemas,
        expression,
        expected,
        &env.slots,
    ) {
        return Err(result_error(
            span,
            format!(
                ".{} {} requires a materialized {} ({detail})",
                method_name,
                position,
                render_schema(expected)
            ),
        ));
    }
    Ok(())
}

/// Retain the checked contextual callback result only after proving the
/// callback result position can realize the omitted logical `Option` field.
fn retain_contextual_callback_result_for_expr(
    expression: &Expr,
    callback_schema: TypeSchema,
    contextual: &TypeSchema,
    span: Span,
    method_name: &str,
    env: &Env,
) -> Result<TypeSchema, CompileError> {
    if method_context_schema_is_known(contextual) && contextual_schema_carries_record(contextual) {
        let TypeSchema::Callable { params, .. } = &callback_schema else {
            return Ok(callback_schema);
        };
        let expected = TypeSchema::Callable {
            params: params.clone(),
            result: Box::new(contextual.clone()),
        };
        require_materialized_context_result(
            expression,
            &expected,
            span,
            method_name,
            "callback result",
            env,
        )?;
    }
    Ok(retain_contextual_callback_result(
        callback_schema,
        contextual,
    ))
}

/// Whether a schema still contains an unsubstituted generic parameter. A
/// branch carrying one cannot be proven resource-free at the generic
/// definition, because a later instantiation may bind it to a resource type.
pub(crate) fn schema_contains_generic_param(schema: &TypeSchema) -> bool {
    match schema {
        TypeSchema::GenericParam(_) => true,
        TypeSchema::Optional(inner) | TypeSchema::Array(inner) | TypeSchema::Map(inner) => {
            schema_contains_generic_param(inner)
        }
        TypeSchema::Result { ok, err } => {
            schema_contains_generic_param(ok) || schema_contains_generic_param(err)
        }
        TypeSchema::ArrayTuple(items) => items.iter().any(schema_contains_generic_param),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().any(schema_contains_generic_param) || schema_contains_generic_param(rest)
        }
        TypeSchema::Object(fields) => fields.values().any(schema_contains_generic_param),
        TypeSchema::Named(_, args) => args.iter().any(schema_contains_generic_param),
        TypeSchema::Callable { params, result } => {
            params.iter().any(schema_contains_generic_param)
                || schema_contains_generic_param(result)
        }
        _ => false,
    }
}

fn require_method_schema(
    env: &Env,
    expected: &TypeSchema,
    actual: &TypeSchema,
    span: Span,
    method: ResultMethod,
    position: &str,
) -> Result<(), CompileError> {
    require_method_schema_named(env, expected, actual, span, method.name(), position)
}

/// Shared assignment check used by both Result and logical Option methods.
fn require_method_schema_named(
    env: &Env,
    expected: &TypeSchema,
    actual: &TypeSchema,
    span: Span,
    method_name: &str,
    position: &str,
) -> Result<(), CompileError> {
    let mismatch = super::typing::schema_assignment_mismatch(
        &env.function_list,
        &env.function_impls,
        &env.struct_schemas,
        expected,
        actual,
    );
    if let Some(detail) = mismatch {
        return Err(result_error(
            span,
            format!(
                ".{} {} expects {} but found {} ({detail})",
                method_name,
                position,
                render_schema(expected),
                render_schema(actual)
            ),
        ));
    }
    Ok(())
}

/// Infer the callback/fallback argument's callable schema, giving an inline
/// closure its contextual parameter types so strict typing never depends on a
/// placeholder `Unknown` parameter.
fn method_callback_schema(
    argument: &Expr,
    param: &TypeSchema,
    contextual_result: Option<&TypeSchema>,
    span: Span,
    method: ResultMethod,
    env: &Env,
) -> Result<TypeSchema, CompileError> {
    callback_schema_for_params(
        argument,
        std::slice::from_ref(param),
        contextual_result,
        span,
        method.name(),
        env,
    )
}

/// Shared contextual callback inference for Result and logical Option
/// methods. `params` is the exact expected callable parameter list, including
/// the empty list for zero-argument Option fallbacks. `contextual_result`
/// carries the already-known callback return schema, when the method owner has
/// one, so each branch can be checked and substituted before the strict
/// callable merge. Without a known result context the branches keep their
/// inferred schemas.
fn callback_schema_for_params(
    argument: &Expr,
    params: &[TypeSchema],
    contextual_result: Option<&TypeSchema>,
    span: Span,
    method_name: &str,
    env: &Env,
) -> Result<TypeSchema, CompileError> {
    // Callable-producing expressions must contribute a callable schema whose
    // closure parameters are the contextually expected ones. Inferring an
    // `if`/`match`/block of closures from the outer state would otherwise
    // produce `Unknown` parameters for unannotated closure parameters.
    match argument {
        Expr::Closure(closure) => {
            let mut nested = env.slots.clone();
            nested.extend(super::typing::contextual_callable_slot_schemas(
                &env.function_list,
                &env.function_impls,
                &env.struct_schemas,
                &env.slots,
                &closure.param_slots,
                Some(params),
                &closure.capture_copies,
            ));
            let callback_schema =
                infer_callable_callback(argument, &nested, span, method_name, env)?;
            contextualize_callback_result(
                argument,
                callback_schema,
                contextual_result,
                span,
                method_name,
                env,
            )
        }
        Expr::IfElse {
            then_expr,
            else_expr,
            ..
        } => {
            let then_schema = callback_schema_for_params(
                then_expr,
                params,
                contextual_result,
                span,
                method_name,
                env,
            )?;
            let else_schema = callback_schema_for_params(
                else_expr,
                params,
                contextual_result,
                span,
                method_name,
                env,
            )?;
            merge_callable_branches_named(then_schema, else_schema, span, method_name)
        }
        Expr::Match { arms, default, .. } => {
            let mut merged: Option<TypeSchema> = None;
            for (_, arm) in arms {
                let arm_schema = callback_schema_for_params(
                    arm,
                    params,
                    contextual_result,
                    span,
                    method_name,
                    env,
                )?;
                merged = Some(match merged {
                    Some(existing) => {
                        merge_callable_branches_named(existing, arm_schema, span, method_name)?
                    }
                    None => arm_schema,
                });
            }
            let default_schema = callback_schema_for_params(
                default,
                params,
                contextual_result,
                span,
                method_name,
                env,
            )?;
            match merged {
                Some(existing) => {
                    merge_callable_branches_named(existing, default_schema, span, method_name)
                }
                None => Ok(default_schema),
            }
        }
        Expr::Block { expr, .. } => {
            callback_schema_for_params(expr, params, contextual_result, span, method_name, env)
        }
        _ => {
            let callback_schema =
                infer_callable_callback(argument, &env.slots, span, method_name, env)?;
            contextualize_callback_result(
                argument,
                callback_schema,
                contextual_result,
                span,
                method_name,
                env,
            )
        }
    }
}

/// Apply the known contextual callback result to one branch before the shared
/// exact merge. The branch result expression must still pass the existing
/// named structural check and the construction-admission walk; incompatible
/// shapes keep their precise rejection instead of being relabelled.
fn contextualize_callback_result(
    expression: &Expr,
    callback_schema: TypeSchema,
    contextual_result: Option<&TypeSchema>,
    span: Span,
    method_name: &str,
    env: &Env,
) -> Result<TypeSchema, CompileError> {
    let Some(contextual) = contextual_result else {
        return Ok(callback_schema);
    };
    if !method_context_schema_is_known(contextual) || !contextual_schema_carries_record(contextual)
    {
        return Ok(callback_schema);
    }
    let TypeSchema::Callable { params, .. } = &callback_schema else {
        return Ok(callback_schema);
    };
    let inferred_result = callback_result_schema(&callback_schema);
    if let Some(detail) = contextual_callback_result_mismatch(env, contextual, &inferred_result) {
        return Err(result_error(
            span,
            format!(
                ".{} callback result expects {} but found {} ({detail})",
                method_name,
                render_schema(contextual),
                render_schema(&inferred_result)
            ),
        ));
    }
    let expected = TypeSchema::Callable {
        params: params.clone(),
        result: Box::new(contextual.clone()),
    };
    require_materialized_context_result(
        expression,
        &expected,
        span,
        method_name,
        "callback result",
        env,
    )?;
    Ok(TypeSchema::Callable {
        params: params.clone(),
        result: Box::new(contextual.clone()),
    })
}

/// Compare a contextual callback result against its inferred counterpart
/// through the same structural field rules used elsewhere, while descending
/// `Option`/`Result` payload branches instead of applying the special exact
/// Result-branch equality used when a whole Result value is compared.
fn contextual_callback_result_mismatch(
    env: &Env,
    expected: &TypeSchema,
    actual: &TypeSchema,
) -> Option<String> {
    match expected {
        TypeSchema::Option(expected_inner) => match actual {
            TypeSchema::Option(actual_inner) => {
                contextual_callback_result_mismatch(env, expected_inner, actual_inner)
            }
            _ => super::typing::schema_assignment_mismatch(
                &env.function_list,
                &env.function_impls,
                &env.struct_schemas,
                expected,
                actual,
            ),
        },
        TypeSchema::Result {
            ok: expected_ok,
            err: expected_err,
        } => match actual {
            TypeSchema::Result {
                ok: actual_ok,
                err: actual_err,
            } => contextual_callback_result_mismatch(env, expected_ok, actual_ok)
                .or_else(|| contextual_callback_result_mismatch(env, expected_err, actual_err)),
            _ => super::typing::schema_assignment_mismatch(
                &env.function_list,
                &env.function_impls,
                &env.struct_schemas,
                expected,
                actual,
            ),
        },
        _ => super::typing::schema_assignment_mismatch(
            &env.function_list,
            &env.function_impls,
            &env.struct_schemas,
            expected,
            actual,
        ),
    }
}

fn infer_callable_callback(
    argument: &Expr,
    slots: &HashMap<LocalSlot, TypeSchema>,
    span: Span,
    method_name: &str,
    env: &Env,
) -> Result<TypeSchema, CompileError> {
    let inferred = super::typing::infer_value_schema(
        &env.function_list,
        &env.function_impls,
        &env.struct_schemas,
        argument,
        slots,
    )
    .ok_or_else(|| {
        result_error(
            span,
            format!(
                ".{} requires a typed callable callback, found an untyped value",
                method_name
            ),
        )
    })?;
    if !matches!(inferred, TypeSchema::Callable { .. }) {
        return Err(result_error(
            span,
            format!(
                ".{} requires a callable callback, found {}",
                method_name,
                render_schema(&inferred)
            ),
        ));
    }
    Ok(inferred)
}

fn merge_callable_branches_named(
    then_schema: TypeSchema,
    else_schema: TypeSchema,
    span: Span,
    method_name: &str,
) -> Result<TypeSchema, CompileError> {
    if then_schema != else_schema {
        return Err(result_error(
            span,
            format!(
                ".{} callback branches produce different callable schemas: {} vs {}",
                method_name,
                render_schema(&then_schema),
                render_schema(&else_schema)
            ),
        ));
    }
    Ok(then_schema)
}

/// The unselected branch of a combinator has no owner destination for
/// resources moved into a closure capture cell, so that composition
/// is rejected rather than silently leaked or copied. A callable produced
/// by a temporary factory call can carry the same owner with no surviving
/// local binding; the factory's returned expression is checked for that
/// capture provenance before lowering. Already-bound callable locals keep
/// their existing owner.
fn reject_resource_capturing_closure(
    argument: &Expr,
    argument_schema: &TypeSchema,
    span: Span,
    method: ResultMethod,
    env: &Env,
) -> Result<(), CompileError> {
    reject_resource_capturing_closure_named(argument, argument_schema, span, method.name(), env)
}

fn reject_resource_capturing_closure_named(
    argument: &Expr,
    argument_schema: &TypeSchema,
    span: Span,
    method_name: &str,
    env: &Env,
) -> Result<(), CompileError> {
    // The inline capture and temporary-factory checks both describe callable
    // callback ownership. A non-callable fallback (`unwrap_or` on a scalar
    // payload) keeps its ordinary ownership rules.
    if !matches!(argument_schema, TypeSchema::Callable { .. }) {
        return Ok(());
    }
    if let Some(schema) = find_resource_capturing_closure(argument, env) {
        return Err(result_error(
            span,
            format!(
                ".{} callback/fallback cannot move a resource value into a closure capture ({}): the unselected branch has no destination for that owner; pass a named function or bind the callable before the method",
                method_name,
                render_schema(&schema)
            ),
        ));
    }
    match find_temporary_callable_capture(argument, env) {
        TemporaryCallableCapture::Free => Ok(()),
        TemporaryCallableCapture::Resource(schema) => Err(result_error(
            span,
            format!(
                ".{} callback/fallback cannot use a temporary callable whose factory moves a resource value into its captures ({}): the unselected branch has no destination for that owner; bind the callable before the method",
                method_name,
                render_schema(&schema)
            ),
        )),
        TemporaryCallableCapture::Unknown => Err(result_error(
            span,
            format!(
                ".{} cannot prove the capture ownership of the temporary callable produced by this call: bind the callable before the method or pass a named function",
                method_name
            ),
        )),
    }
}

#[derive(Clone, Debug)]
enum TemporaryCallableCapture {
    Free,
    Resource(TypeSchema),
    Unknown,
}

impl TemporaryCallableCapture {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Resource(schema), _) | (_, Self::Resource(schema)) => Self::Resource(schema),
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Free, Self::Free) => Self::Free,
        }
    }
}

/// A snapshot of local slot schemas plus callable-typed local definitions,
/// used to inspect a factory's returned value without re-entering the main
/// Result resolver.
#[derive(Clone)]
struct CaptureWalk<'a> {
    slots: HashMap<LocalSlot, TypeSchema>,
    defs: HashMap<LocalSlot, LocalDefinition>,
    /// Slots whose storage belongs to the producer scope currently being
    /// walked. A returned `Var` of one of these dies with the producer; a
    /// `Var` of any other slot is a caller-owned binding and keeps its
    /// existing owner rule. The root walk starts with an empty set.
    owned_locals: HashSet<LocalSlot>,
    /// Capture facts for callable-typed parameters, derived from the actual
    /// argument expressions at the call site.
    param_facts: HashMap<LocalSlot, TemporaryCallableCapture>,
    /// Callable source slots in this producer scope that may be written
    /// through a shared capture cell. Persisted across assignments, branch
    /// joins, blocks and loops; a later binding must not restore `Free`.
    volatile_sources: HashSet<LocalSlot>,
    env: &'a Env,
}

fn find_temporary_callable_capture(expr: &Expr, env: &Env) -> TemporaryCallableCapture {
    let walk = CaptureWalk {
        slots: env.slots.clone(),
        defs: env.local_defs.clone(),
        owned_locals: HashSet::new(),
        param_facts: HashMap::new(),
        volatile_sources: env.volatile_sources.clone(),
        env,
    };
    let mut visiting_slots = HashSet::new();
    let mut visiting_functions = HashSet::new();
    temporary_callable_capture(expr, &walk, &mut visiting_slots, &mut visiting_functions, 0)
}

/// Capture provenance of the callable value produced by `expr` at runtime.
/// Bare locals stay with their existing owner rules; only call-produced,
/// IIFE-produced and structured-expression callables are inspected here.
fn temporary_callable_capture(
    expr: &Expr,
    walk: &CaptureWalk<'_>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> TemporaryCallableCapture {
    if depth > 8 {
        return TemporaryCallableCapture::Unknown;
    }
    match expr {
        Expr::Call(index, _, args, _, _) => call_return_capture(
            *index,
            args,
            walk,
            visiting_slots,
            visiting_functions,
            depth,
        ),
        Expr::LocalCall(slot, _, args, _) => {
            local_call_capture(*slot, args, walk, visiting_slots, visiting_functions, depth)
        }
        Expr::ClosureCall(closure, args) => closure_call_return_capture(
            closure,
            args,
            walk,
            visiting_slots,
            visiting_functions,
            depth,
        ),
        Expr::Block { stmts, expr } => {
            let mut nested = CaptureWalk {
                slots: walk.slots.clone(),
                defs: walk.defs.clone(),
                owned_locals: walk.owned_locals.clone(),
                param_facts: walk.param_facts.clone(),
                volatile_sources: walk.volatile_sources.clone(),
                env: walk.env,
            };
            bind_stmts(stmts, &mut nested);
            temporary_callable_capture(expr, &nested, visiting_slots, visiting_functions, depth + 1)
        }
        Expr::IfElse {
            then_expr,
            else_expr,
            ..
        } => {
            let then_capture = temporary_callable_capture(
                then_expr,
                walk,
                visiting_slots,
                visiting_functions,
                depth + 1,
            );
            let else_capture = temporary_callable_capture(
                else_expr,
                walk,
                visiting_slots,
                visiting_functions,
                depth + 1,
            );
            then_capture.merge(else_capture)
        }
        Expr::Match { arms, default, .. } => {
            let mut merged = TemporaryCallableCapture::Free;
            for (_, arm) in arms {
                merged = merged.merge(temporary_callable_capture(
                    arm,
                    walk,
                    visiting_slots,
                    visiting_functions,
                    depth + 1,
                ));
            }
            merged.merge(temporary_callable_capture(
                default,
                walk,
                visiting_slots,
                visiting_functions,
                depth + 1,
            ))
        }
        Expr::Closure(closure) => closure_capture(closure, walk),
        Expr::FunctionRef(index, _) => function_value_capture(*index, walk, visiting_functions),
        // A returned producer-local resolves through the definition/capture
        // facts recorded for that scope. A caller-owned binding (the root
        // prebound local, or a captured user local) keeps its existing owner.
        Expr::Var(slot) | Expr::MoveVar(slot) => local_value_capture(*slot, walk),
        // Scalar leaves cannot produce a callable value; every other
        // unmodeled callable-producing expression is unproven, not Free.
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_) => TemporaryCallableCapture::Free,
        _ => TemporaryCallableCapture::Unknown,
    }
}

/// Capture provenance of the callable value read from `slot` at runtime.
fn local_value_capture(slot: LocalSlot, walk: &CaptureWalk<'_>) -> TemporaryCallableCapture {
    if let Some(fact) = walk.param_facts.get(&slot) {
        return fact.clone();
    }
    if !walk.owned_locals.contains(&slot) {
        // A persistent caller binding is not a temporary producer owner.
        return TemporaryCallableCapture::Free;
    }
    match walk.defs.get(&slot) {
        Some(definition) => definition.capture.clone(),
        None => TemporaryCallableCapture::Unknown,
    }
}

fn call_return_capture(
    index: u16,
    args: &[Expr],
    walk: &CaptureWalk<'_>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> TemporaryCallableCapture {
    if depth > 8 || !visiting_functions.insert(index) {
        return TemporaryCallableCapture::Unknown;
    }
    let result = match (
        walk.env.functions.get(&index),
        walk.env.function_impls.get(&index),
    ) {
        (Some(function), Some(implementation)) => {
            let nested = function_capture_walk(
                function,
                implementation,
                args,
                walk,
                visiting_slots,
                visiting_functions,
                depth,
            );
            // The callee's own local slots are a distinct lexical scope even
            // when a sibling function reuses the same numeric LocalSlot.
            let mut callee_slots = HashSet::new();
            temporary_callable_capture(
                &implementation.body_expr,
                &nested,
                &mut callee_slots,
                visiting_functions,
                depth + 1,
            )
        }
        // A host-produced callable has no inspectable guest capture story.
        (Some(_), None) => TemporaryCallableCapture::Unknown,
        (None, _) => TemporaryCallableCapture::Unknown,
    };
    visiting_functions.remove(&index);
    result
}

fn local_call_capture(
    slot: LocalSlot,
    args: &[Expr],
    walk: &CaptureWalk<'_>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> TemporaryCallableCapture {
    local_callable_return_capture(
        slot,
        args,
        walk,
        visiting_slots,
        visiting_functions,
        depth,
        0,
    )
}

fn local_callable_return_capture(
    slot: LocalSlot,
    args: &[Expr],
    walk: &CaptureWalk<'_>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
    hops: usize,
) -> TemporaryCallableCapture {
    if hops > 8 || depth > 8 || !visiting_slots.insert(slot) {
        return TemporaryCallableCapture::Unknown;
    }
    let result = match walk.defs.get(&slot) {
        Some(definition) => match definition.target.as_deref() {
            Some(CallableTarget::Function(index)) => {
                // The callable value's target is frozen at binding time; only
                // the actual arguments are evaluated against the call-site
                // facts. Captured source schemas use the binding snapshot.
                let target_walk = CaptureWalk {
                    slots: definition.slots.clone(),
                    defs: walk.defs.clone(),
                    owned_locals: walk.owned_locals.clone(),
                    param_facts: walk.param_facts.clone(),
                    volatile_sources: walk.volatile_sources.clone(),
                    env: walk.env,
                };
                call_return_capture(
                    *index,
                    args,
                    &target_walk,
                    visiting_slots,
                    visiting_functions,
                    depth,
                )
            }
            Some(CallableTarget::Closure(closure)) => {
                let mut callee_slots = HashSet::new();
                let nested = closure_body_walk(
                    closure,
                    &definition.slots,
                    args,
                    walk,
                    visiting_slots,
                    visiting_functions,
                    depth,
                );
                temporary_callable_capture(
                    &closure.body,
                    &nested,
                    &mut callee_slots,
                    visiting_functions,
                    depth + 1,
                )
            }
            None => TemporaryCallableCapture::Unknown,
        },
        None => TemporaryCallableCapture::Unknown,
    };
    visiting_slots.remove(&slot);
    result
}

fn closure_call_return_capture(
    closure: &ClosureExpr,
    args: &[Expr],
    walk: &CaptureWalk<'_>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> TemporaryCallableCapture {
    let mut callee_slots = HashSet::new();
    let nested = closure_body_walk(
        closure,
        &walk.slots,
        args,
        walk,
        visiting_slots,
        visiting_functions,
        depth,
    );
    temporary_callable_capture(
        &closure.body,
        &nested,
        &mut callee_slots,
        visiting_functions,
        depth + 1,
    )
}

fn argument_schemas(
    param_slots: &[LocalSlot],
    args: &[Expr],
    walk: &CaptureWalk<'_>,
) -> Option<HashMap<LocalSlot, TypeSchema>> {
    let mut schemas = HashMap::new();
    for (slot, argument) in param_slots.iter().zip(args.iter()) {
        let schema = super::typing::infer_value_schema(
            &walk.env.function_list,
            &walk.env.function_impls,
            &walk.env.struct_schemas,
            argument,
            &walk.slots,
        )?;
        schemas.insert(*slot, schema);
    }
    Some(schemas)
}

fn closure_body_walk<'a>(
    closure: &ClosureExpr,
    slots: &HashMap<LocalSlot, TypeSchema>,
    args: &[Expr],
    caller: &CaptureWalk<'a>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> CaptureWalk<'a> {
    let mut nested_slots = slots.clone();
    for (source, captured) in &closure.capture_copies {
        if let Some(schema) = slots.get(source) {
            nested_slots.insert(*captured, schema.clone());
        }
    }
    if let Some(arg_schemas) = argument_schemas(&closure.param_slots, args, caller) {
        nested_slots.extend(arg_schemas);
    }
    let mut param_facts = HashMap::new();
    for (slot, argument) in closure.param_slots.iter().zip(args.iter()) {
        param_facts.insert(
            *slot,
            temporary_callable_capture(
                argument,
                caller,
                visiting_slots,
                visiting_functions,
                depth + 1,
            ),
        );
    }
    let mut owned_locals: HashSet<LocalSlot> = closure.param_slots.iter().copied().collect();
    owned_locals.extend(closure.capture_copies.iter().map(|(_, captured)| *captured));
    let volatile_sources = captured_volatile_slots(
        &closure.capture_copies,
        &caller.volatile_sources,
        &nested_slots,
    );
    CaptureWalk {
        slots: nested_slots,
        defs: HashMap::new(),
        owned_locals,
        param_facts,
        volatile_sources,
        env: caller.env,
    }
}

fn function_value_capture(
    index: u16,
    walk: &CaptureWalk<'_>,
    visiting_functions: &mut HashSet<u16>,
) -> TemporaryCallableCapture {
    if !visiting_functions.insert(index) {
        return TemporaryCallableCapture::Unknown;
    }
    let result = match walk.env.function_impls.get(&index) {
        Some(implementation) => {
            let mut verdict = TemporaryCallableCapture::Free;
            for (source, _) in &implementation.capture_copies {
                match walk.slots.get(source) {
                    Some(schema)
                        if schema.contains_resource_with_named_types(&walk.env.struct_schemas) =>
                    {
                        verdict = TemporaryCallableCapture::Resource(schema.clone());
                        break;
                    }
                    Some(_) => {}
                    None => verdict = TemporaryCallableCapture::Unknown,
                }
            }
            verdict
        }
        None => TemporaryCallableCapture::Free,
    };
    visiting_functions.remove(&index);
    result
}

fn closure_capture(closure: &ClosureExpr, walk: &CaptureWalk<'_>) -> TemporaryCallableCapture {
    let mut verdict = TemporaryCallableCapture::Free;
    for (source, _) in &closure.capture_copies {
        match walk.slots.get(source) {
            Some(schema) if schema.contains_resource_with_named_types(&walk.env.struct_schemas) => {
                return TemporaryCallableCapture::Resource(schema.clone());
            }
            Some(TypeSchema::Callable { .. }) => {
                let nested = if let Some(fact) = walk.param_facts.get(source) {
                    fact.clone()
                } else {
                    match walk.defs.get(source) {
                        Some(definition) => definition.capture.clone(),
                        None => TemporaryCallableCapture::Unknown,
                    }
                };
                verdict = verdict.merge(nested);
            }
            Some(_) => {}
            None => verdict = verdict.merge(TemporaryCallableCapture::Unknown),
        }
    }
    verdict
}

/// Capture fact frozen for the callable value produced by `expr` at this
/// binding point.
fn binding_value_capture(expr: &Expr, walk: &CaptureWalk<'_>) -> TemporaryCallableCapture {
    temporary_callable_capture(expr, walk, &mut HashSet::new(), &mut HashSet::new(), 0)
}

/// Resolve an immutable callable target at the binding point. Aliases copy
/// the target already resolved for the source definition; a callable derived
/// from an opaque argument has no statically known target.
fn binding_target(
    expr: &Expr,
    defs: &HashMap<LocalSlot, LocalDefinition>,
    param_facts: Option<&HashMap<LocalSlot, TemporaryCallableCapture>>,
) -> Option<Arc<CallableTarget>> {
    match expr {
        Expr::FunctionRef(index, _) => Some(Arc::new(CallableTarget::Function(*index))),
        Expr::Closure(closure) => Some(Arc::new(CallableTarget::Closure(closure.clone()))),
        Expr::Var(slot) | Expr::MoveVar(slot) => {
            if param_facts.is_some_and(|facts| facts.contains_key(slot)) {
                return None;
            }
            defs.get(slot)
                .and_then(|definition| definition.target.clone())
        }
        _ => None,
    }
}

fn callable_env_definition(expr: &Expr, env: &Env) -> LocalDefinition {
    let walk = CaptureWalk {
        slots: env.slots.clone(),
        defs: env.local_defs.clone(),
        owned_locals: HashSet::new(),
        param_facts: HashMap::new(),
        volatile_sources: env.volatile_sources.clone(),
        env,
    };
    LocalDefinition {
        capture: binding_value_capture(expr, &walk),
        target: binding_target(expr, &walk.defs, None),
        slots: env.slots.clone(),
    }
}

fn definition_capture(definition: Option<&LocalDefinition>) -> TemporaryCallableCapture {
    definition
        .map(|definition| definition.capture.clone())
        .unwrap_or(TemporaryCallableCapture::Unknown)
}

fn same_binding_target(
    then_definition: Option<&LocalDefinition>,
    else_definition: Option<&LocalDefinition>,
) -> Option<Arc<CallableTarget>> {
    let then_target = then_definition?.target.as_ref()?;
    let else_target = else_definition?.target.as_ref()?;
    if Arc::ptr_eq(then_target, else_target) {
        return Some(then_target.clone());
    }
    match (then_target.as_ref(), else_target.as_ref()) {
        (CallableTarget::Function(then_index), CallableTarget::Function(else_index))
            if then_index == else_index =>
        {
            Some(then_target.clone())
        }
        _ => None,
    }
}

/// Join two branch outcomes for every callable binding that existed before
/// the branch. Bindings introduced inside one branch are branch-local; a
/// binding dropped on one path becomes `Unknown`.
fn join_definitions(
    before: &HashMap<LocalSlot, LocalDefinition>,
    then_defs: &HashMap<LocalSlot, LocalDefinition>,
    else_defs: &HashMap<LocalSlot, LocalDefinition>,
) -> HashMap<LocalSlot, LocalDefinition> {
    let mut merged = HashMap::new();
    for slot in before.keys() {
        let then_definition = then_defs.get(slot);
        let else_definition = else_defs.get(slot);
        let slots = then_definition
            .or(else_definition)
            .or_else(|| before.get(slot))
            .map(|definition| definition.slots.clone())
            .unwrap_or_default();
        merged.insert(
            *slot,
            LocalDefinition {
                capture: definition_capture(then_definition)
                    .merge(definition_capture(else_definition)),
                target: same_binding_target(then_definition, else_definition),
                slots,
            },
        );
    }
    merged
}

fn invalidate_local_definitions(
    defs: &mut HashMap<LocalSlot, LocalDefinition>,
    written: &HashSet<LocalSlot>,
) {
    for slot in written {
        if let Some(definition) = defs.get_mut(slot) {
            definition.capture = TemporaryCallableCapture::Unknown;
            definition.target = None;
        }
    }
}

fn function_capture_walk<'a>(
    function: &FunctionDecl,
    implementation: &FunctionImpl,
    args: &[Expr],
    caller: &CaptureWalk<'a>,
    visiting_slots: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
    depth: usize,
) -> CaptureWalk<'a> {
    let mut slots = HashMap::new();
    let mut owned_locals = HashSet::new();
    for (slot, schema) in implementation
        .param_slots
        .iter()
        .zip(function.arg_schemas.iter())
    {
        if let Some(schema) = schema {
            slots.insert(*slot, schema.clone());
        }
        owned_locals.insert(*slot);
    }
    for (source, captured) in &implementation.capture_copies {
        if let Some(schema) = caller
            .slots
            .get(source)
            .or_else(|| caller.env.slots.get(source))
        {
            slots.insert(*captured, schema.clone());
        }
        owned_locals.insert(*captured);
    }
    let mut param_facts = HashMap::new();
    for ((slot, schema), argument) in implementation
        .param_slots
        .iter()
        .zip(function.arg_schemas.iter())
        .zip(args.iter())
    {
        if schema
            .as_ref()
            .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }))
        {
            param_facts.insert(
                *slot,
                temporary_callable_capture(
                    argument,
                    caller,
                    visiting_slots,
                    visiting_functions,
                    depth + 1,
                ),
            );
        }
    }
    let volatile_sources = captured_volatile_slots(
        &implementation.capture_copies,
        &caller.volatile_sources,
        &slots,
    );
    let mut walk = CaptureWalk {
        slots,
        defs: HashMap::new(),
        owned_locals,
        param_facts,
        volatile_sources,
        env: caller.env,
    };
    bind_stmts(&implementation.body_stmts, &mut walk);
    walk
}

fn bind_stmts(stmts: &[Stmt], walk: &mut CaptureWalk<'_>) {
    for stmt in stmts {
        bind_stmt(stmt, walk);
    }
}

fn bind_stmt(stmt: &Stmt, walk: &mut CaptureWalk<'_>) {
    match stmt {
        Stmt::Noop { .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::FuncDecl {
            index, has_impl, ..
        } => {
            if *has_impl {
                let sources = function_capture_targets(*index, walk.env);
                mark_walk_volatile_sources(walk, sources);
            }
        }
        Stmt::ClosureLet { closure, .. } => {
            let sources = closure_capture_targets(closure, walk.env);
            mark_walk_volatile_sources(walk, sources);
        }
        Stmt::Let {
            index,
            declared_schema,
            expr,
            ..
        } => {
            apply_expr_effects(expr, walk);
            record_callable_binding(*index, expr, declared_schema.as_ref(), true, walk);
        }
        Stmt::Assign { index, expr, .. } => {
            apply_expr_effects(expr, walk);
            record_callable_binding(*index, expr, None, false, walk);
        }
        Stmt::Expr { expr, .. } => apply_expr_effects(expr, walk),
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            apply_expr_effects(condition, walk);
            let mut then_walk = walk.clone();
            bind_stmts(then_branch, &mut then_walk);
            let mut else_walk = walk.clone();
            bind_stmts(else_branch, &mut else_walk);
            join_branch_walks(walk, &then_walk, &else_walk);
        }
        Stmt::While {
            condition, body, ..
        } => {
            apply_expr_effects(condition, walk);
            let mut written = HashSet::new();
            collect_expr_writes(condition, &mut written);
            collect_stmt_list_writes(body, &mut written);
            invalidate_possible_writes(walk, &written);
        }
        Stmt::For {
            init,
            condition,
            post,
            body,
            ..
        } => {
            bind_stmt(init, walk);
            apply_expr_effects(condition, walk);
            let mut written = HashSet::new();
            collect_expr_writes(condition, &mut written);
            collect_stmt_writes(post, &mut written);
            collect_stmt_list_writes(body, &mut written);
            invalidate_possible_writes(walk, &written);
        }
        Stmt::Drop { index, .. } => {
            walk.slots.remove(index);
            walk.defs.remove(index);
            walk.owned_locals.remove(index);
            walk.param_facts.remove(index);
        }
    }
}

fn record_callable_binding(
    index: LocalSlot,
    expr: &Expr,
    declared_schema: Option<&TypeSchema>,
    declare: bool,
    walk: &mut CaptureWalk<'_>,
) {
    let schema = declared_schema
        .cloned()
        .or_else(|| {
            super::typing::infer_value_schema(
                &walk.env.function_list,
                &walk.env.function_impls,
                &walk.env.struct_schemas,
                expr,
                &walk.slots,
            )
        })
        .filter(|schema| !matches!(schema, TypeSchema::Unknown));
    if let Some(schema) = schema {
        walk.slots.insert(index, schema);
    }
    if declare {
        walk.owned_locals.insert(index);
    }
    walk.param_facts.remove(&index);
    if walk.volatile_sources.contains(&index) {
        if is_callable_slot(&walk.slots, index) {
            walk.defs.insert(index, volatile_definition(&walk.slots));
        } else {
            walk.defs.remove(&index);
        }
        return;
    }
    let is_callable = walk
        .slots
        .get(&index)
        .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }));
    if is_callable {
        let capture = binding_value_capture(expr, walk);
        let target = binding_target(expr, &walk.defs, Some(&walk.param_facts));
        walk.defs.insert(
            index,
            LocalDefinition {
                capture,
                target,
                slots: walk.slots.clone(),
            },
        );
    } else {
        walk.defs.remove(&index);
    }
}

fn is_callable_slot(slots: &HashMap<LocalSlot, TypeSchema>, slot: LocalSlot) -> bool {
    slots
        .get(&slot)
        .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }))
}

fn callable_outer_slots(walk: &CaptureWalk<'_>) -> HashSet<LocalSlot> {
    let mut slots: HashSet<LocalSlot> = walk.defs.keys().copied().collect();
    slots.extend(walk.param_facts.keys().copied());
    for slot in &walk.owned_locals {
        if walk
            .slots
            .get(slot)
            .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }))
        {
            slots.insert(*slot);
        }
    }
    slots
}

fn join_branch_walks(
    walk: &mut CaptureWalk<'_>,
    then_walk: &CaptureWalk<'_>,
    else_walk: &CaptureWalk<'_>,
) {
    let before_defs = walk.defs.clone();
    let before_params = walk.param_facts.clone();
    let mut slots: HashSet<LocalSlot> = callable_outer_slots(walk);
    slots.extend(before_defs.keys().copied());
    let mut merged_defs = HashMap::new();
    for slot in slots {
        let then_definition = then_walk.defs.get(&slot);
        let else_definition = else_walk.defs.get(&slot);
        let before_definition = before_defs.get(&slot);
        if then_definition.is_none() && else_definition.is_none() && before_definition.is_none() {
            continue;
        }
        let slots = then_definition
            .or(else_definition)
            .or(before_definition)
            .map(|definition| definition.slots.clone())
            .unwrap_or_default();
        merged_defs.insert(
            slot,
            LocalDefinition {
                capture: definition_capture(then_definition)
                    .merge(definition_capture(else_definition)),
                target: same_binding_target(then_definition, else_definition),
                slots,
            },
        );
    }
    let mut merged_params = HashMap::new();
    for (slot, before_fact) in &before_params {
        if let (Some(then_fact), Some(else_fact)) = (
            then_walk.param_facts.get(slot),
            else_walk.param_facts.get(slot),
        ) {
            merged_params.insert(
                *slot,
                before_fact
                    .clone()
                    .merge(then_fact.clone())
                    .merge(else_fact.clone()),
            );
        }
    }
    walk.defs = merged_defs;
    walk.param_facts = merged_params;
    walk.volatile_sources
        .extend(then_walk.volatile_sources.iter().copied());
    walk.volatile_sources
        .extend(else_walk.volatile_sources.iter().copied());
    let volatile = walk.volatile_sources.clone();
    invalidate_possible_writes(walk, &volatile);
}

fn invalidate_possible_writes(walk: &mut CaptureWalk<'_>, written: &HashSet<LocalSlot>) {
    for slot in written {
        let callable_slot = walk.defs.contains_key(slot)
            || walk
                .slots
                .get(slot)
                .is_some_and(|schema| matches!(schema, TypeSchema::Callable { .. }));
        if !callable_slot || (!walk.owned_locals.contains(slot) && !walk.defs.contains_key(slot)) {
            continue;
        }
        walk.param_facts.remove(slot);
        walk.defs.insert(*slot, volatile_definition(&walk.slots));
    }
}

fn volatile_definition(slots: &HashMap<LocalSlot, TypeSchema>) -> LocalDefinition {
    LocalDefinition {
        capture: TemporaryCallableCapture::Unknown,
        target: None,
        slots: slots.clone(),
    }
}

fn mark_env_volatile_sources(env: &mut Env, sources: HashSet<LocalSlot>) {
    let sources: HashSet<LocalSlot> = sources
        .into_iter()
        .filter(|slot| is_callable_slot(&env.slots, *slot))
        .collect();
    env.volatile_sources.extend(sources.iter().copied());
    invalidate_local_definitions(&mut env.local_defs, &sources);
}

fn mark_walk_volatile_sources(walk: &mut CaptureWalk<'_>, sources: HashSet<LocalSlot>) {
    let sources: HashSet<LocalSlot> = sources
        .into_iter()
        .filter(|slot| is_callable_slot(&walk.slots, *slot))
        .collect();
    walk.volatile_sources.extend(sources.iter().copied());
    invalidate_possible_writes(walk, &sources);
}

/// Volatile facts for a fresh callee frame, derived only from the actual
/// `(source, captured)` capture pairs. A caller volatile source poisons the
/// callee slot that captures it; the caller's numeric slot set is never
/// copied across the lexical frame, so an unrelated private/parameter slot
/// that happens to reuse the same integer id keeps its own trust.
fn captured_volatile_slots(
    capture_copies: &[(LocalSlot, LocalSlot)],
    caller_volatile_sources: &HashSet<LocalSlot>,
    callee_slots: &HashMap<LocalSlot, TypeSchema>,
) -> HashSet<LocalSlot> {
    capture_copies
        .iter()
        .filter(|(source, _)| caller_volatile_sources.contains(source))
        .map(|(_, captured)| *captured)
        .filter(|captured| is_callable_slot(callee_slots, *captured))
        .collect()
}

/// Slots in the frame enclosing `closure` whose values its body may write
/// through the closure's shared capture cells. Nested capture producers are
/// mapped through their own `capture_copies`; the closure is conservatively
/// treated as possibly invoked.
fn closure_capture_targets(closure: &ClosureExpr, env: &Env) -> HashSet<LocalSlot> {
    closure_capture_targets_inner(closure, env, &mut HashSet::new())
}

fn closure_capture_targets_inner(
    closure: &ClosureExpr,
    env: &Env,
    visiting_functions: &mut HashSet<u16>,
) -> HashSet<LocalSlot> {
    let mut written = HashSet::new();
    collect_capture_body_writes(&closure.body, env, &mut written, visiting_functions);
    closure
        .capture_copies
        .iter()
        .filter(|(_, captured)| written.contains(captured))
        .map(|(source, _)| *source)
        .collect()
}

fn function_capture_targets(index: u16, env: &Env) -> HashSet<LocalSlot> {
    function_capture_targets_inner(index, env, &mut HashSet::new())
}

fn function_capture_targets_inner(
    index: u16,
    env: &Env,
    visiting_functions: &mut HashSet<u16>,
) -> HashSet<LocalSlot> {
    let Some(implementation) = env.function_impls.get(&index) else {
        return HashSet::new();
    };
    if !visiting_functions.insert(index) {
        return HashSet::new();
    }
    let mut written = HashSet::new();
    for stmt in &implementation.body_stmts {
        collect_capture_stmt_writes(stmt, env, &mut written, visiting_functions);
    }
    collect_capture_body_writes(
        &implementation.body_expr,
        env,
        &mut written,
        visiting_functions,
    );
    let targets = implementation
        .capture_copies
        .iter()
        .filter(|(_, captured)| written.contains(captured))
        .map(|(source, _)| *source)
        .collect();
    visiting_functions.remove(&index);
    targets
}

fn collect_capture_body_writes(
    expr: &Expr,
    env: &Env,
    written: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
) {
    collect_expr_writes(expr, written);
    collect_capture_expr_producers(expr, env, written, visiting_functions);
}

fn collect_capture_stmt_writes(
    stmt: &Stmt,
    env: &Env,
    written: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
) {
    match stmt {
        Stmt::Noop { .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::Let { index, expr, .. } | Stmt::Assign { index, expr, .. } => {
            written.insert(*index);
            collect_capture_body_writes(expr, env, written, visiting_functions);
        }
        Stmt::ClosureLet { closure, .. } => {
            written.extend(closure_capture_targets_inner(
                closure,
                env,
                visiting_functions,
            ));
        }
        Stmt::FuncDecl {
            index, has_impl, ..
        } => {
            if *has_impl {
                written.extend(function_capture_targets_inner(
                    *index,
                    env,
                    visiting_functions,
                ));
            }
        }
        Stmt::Expr { expr, .. } => {
            collect_capture_body_writes(expr, env, written, visiting_functions);
        }
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_capture_body_writes(condition, env, written, visiting_functions);
            for nested in then_branch {
                collect_capture_stmt_writes(nested, env, written, visiting_functions);
            }
            for nested in else_branch {
                collect_capture_stmt_writes(nested, env, written, visiting_functions);
            }
        }
        Stmt::For {
            init,
            condition,
            post,
            body,
            ..
        } => {
            collect_capture_stmt_writes(init, env, written, visiting_functions);
            collect_capture_body_writes(condition, env, written, visiting_functions);
            collect_capture_stmt_writes(post, env, written, visiting_functions);
            for nested in body {
                collect_capture_stmt_writes(nested, env, written, visiting_functions);
            }
        }
        Stmt::While {
            condition, body, ..
        } => {
            collect_capture_body_writes(condition, env, written, visiting_functions);
            for nested in body {
                collect_capture_stmt_writes(nested, env, written, visiting_functions);
            }
        }
        Stmt::Drop { index, .. } => {
            written.insert(*index);
        }
    }
}

fn collect_capture_expr_producers(
    expr: &Expr,
    env: &Env,
    written: &mut HashSet<LocalSlot>,
    visiting_functions: &mut HashSet<u16>,
) {
    match expr {
        Expr::Closure(closure) => {
            written.extend(closure_capture_targets_inner(
                closure,
                env,
                visiting_functions,
            ));
        }
        Expr::ClosureCall(closure, args) => {
            written.extend(closure_capture_targets_inner(
                closure,
                env,
                visiting_functions,
            ));
            for argument in args {
                collect_capture_expr_producers(argument, env, written, visiting_functions);
            }
        }
        Expr::FunctionRef(index, _) => {
            written.extend(function_capture_targets_inner(
                *index,
                env,
                visiting_functions,
            ));
        }
        Expr::Block { stmts, expr } => {
            for stmt in stmts {
                collect_capture_stmt_writes(stmt, env, written, visiting_functions);
            }
            collect_capture_expr_producers(expr, env, written, visiting_functions);
        }
        Expr::OptionalGet { container, key, .. } => {
            collect_capture_expr_producers(container, env, written, visiting_functions);
            collect_capture_expr_producers(key, env, written, visiting_functions);
        }
        Expr::OptionUnwrapOr {
            value, fallback, ..
        } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
            collect_capture_expr_producers(fallback, env, written, visiting_functions);
        }
        Expr::Call(_, _, args, _, _)
        | Expr::ModuleCall(_, _, args, _)
        | Expr::LocalCall(_, _, args, _) => {
            for argument in args {
                collect_capture_expr_producers(argument, env, written, visiting_functions);
            }
        }
        Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs)
        | Expr::Div(lhs, rhs)
        | Expr::Mod(lhs, rhs)
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::Eq(lhs, rhs)
        | Expr::Lt(lhs, rhs)
        | Expr::Gt(lhs, rhs) => {
            collect_capture_expr_producers(lhs, env, written, visiting_functions);
            collect_capture_expr_producers(rhs, env, written, visiting_functions);
        }
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => {
            collect_capture_expr_producers(inner, env, written, visiting_functions);
        }
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_capture_expr_producers(condition, env, written, visiting_functions);
            collect_capture_expr_producers(then_expr, env, written, visiting_functions);
            collect_capture_expr_producers(else_expr, env, written, visiting_functions);
        }
        Expr::Match {
            value,
            arms,
            default,
            ..
        } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
            for (_, arm) in arms {
                collect_capture_expr_producers(arm, env, written, visiting_functions);
            }
            collect_capture_expr_producers(default, env, written, visiting_functions);
        }
        Expr::ResultConstruct { payload, .. } => {
            collect_capture_expr_producers(payload, env, written, visiting_functions);
        }
        Expr::ResultQuery { value, .. } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
        }
        Expr::ResultTry { value, .. } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
        }
        Expr::ResultConvert { value, .. } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
        }
        Expr::ResultMatch {
            value,
            ok_expr,
            err_expr,
            ..
        } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
            collect_capture_expr_producers(ok_expr, env, written, visiting_functions);
            collect_capture_expr_producers(err_expr, env, written, visiting_functions);
        }
        Expr::ResultMethod {
            receiver, argument, ..
        } => {
            collect_capture_expr_producers(receiver, env, written, visiting_functions);
            collect_capture_expr_producers(argument, env, written, visiting_functions);
        }
        Expr::OptionMethod {
            receiver, argument, ..
        } => {
            collect_capture_expr_producers(receiver, env, written, visiting_functions);
            collect_capture_expr_producers(argument, env, written, visiting_functions);
        }
        Expr::OptionConstruct { payload, .. } => {
            if let Some(payload) = payload {
                collect_capture_expr_producers(payload, env, written, visiting_functions);
            }
        }
        Expr::OptionMatch {
            value,
            some_expr,
            none_expr,
            ..
        } => {
            collect_capture_expr_producers(value, env, written, visiting_functions);
            collect_capture_expr_producers(some_expr, env, written, visiting_functions);
            collect_capture_expr_producers(none_expr, env, written, visiting_functions);
        }
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_)
        | Expr::ModuleFunctionRef(_, _)
        | Expr::UnresolvedFunctionRef { .. }
        | Expr::Var(_)
        | Expr::MoveVar(_)
        | Expr::MoveField { .. }
        | Expr::MoveIndex { .. } => {}
    }
}

fn copy_outer_callable_state(walk: &mut CaptureWalk<'_>, nested: &CaptureWalk<'_>) {
    let outer = callable_outer_slots(walk);
    let mut defs = HashMap::new();
    for slot in outer {
        if let Some(definition) = nested.defs.get(&slot) {
            defs.insert(slot, definition.clone());
        } else if walk.defs.contains_key(&slot) {
            defs.insert(
                slot,
                LocalDefinition {
                    capture: TemporaryCallableCapture::Unknown,
                    target: None,
                    slots: walk.slots.clone(),
                },
            );
        }
    }
    let mut param_facts = HashMap::new();
    for slot in walk.param_facts.keys() {
        if let Some(fact) = nested.param_facts.get(slot) {
            param_facts.insert(*slot, fact.clone());
        }
    }
    walk.defs = defs;
    walk.param_facts = param_facts;
    walk.volatile_sources
        .extend(nested.volatile_sources.iter().copied());
    let volatile = walk.volatile_sources.clone();
    invalidate_possible_writes(walk, &volatile);
}

/// Apply the writes that evaluating `expr` can perform on callable slots in
/// the enclosing walk. Branch arms are analyzed from the same input state and
/// joined; the right operand of `&&`/`||` is joined with the state where it
/// is skipped.
fn apply_expr_effects(expr: &Expr, walk: &mut CaptureWalk<'_>) {
    match expr {
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_)
        | Expr::ModuleFunctionRef(_, _)
        | Expr::UnresolvedFunctionRef { .. }
        | Expr::Var(_)
        | Expr::MoveVar(_)
        | Expr::MoveField { .. }
        | Expr::MoveIndex { .. } => {}
        Expr::Closure(closure) => {
            let sources = closure_capture_targets(closure, walk.env);
            mark_walk_volatile_sources(walk, sources);
        }
        Expr::FunctionRef(index, _) => {
            let sources = function_capture_targets(*index, walk.env);
            mark_walk_volatile_sources(walk, sources);
        }
        Expr::OptionalGet { container, key, .. } => {
            apply_expr_effects(container, walk);
            apply_expr_effects(key, walk);
        }
        Expr::OptionUnwrapOr {
            value, fallback, ..
        } => {
            apply_expr_effects(value, walk);
            apply_expr_effects(fallback, walk);
        }
        Expr::Call(_, _, args, _, _)
        | Expr::ModuleCall(_, _, args, _)
        | Expr::LocalCall(_, _, args, _) => {
            for argument in args {
                apply_expr_effects(argument, walk);
            }
        }
        Expr::ClosureCall(closure, args) => {
            let sources = closure_capture_targets(closure, walk.env);
            mark_walk_volatile_sources(walk, sources);
            for argument in args {
                apply_expr_effects(argument, walk);
            }
        }
        Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs)
        | Expr::Div(lhs, rhs)
        | Expr::Mod(lhs, rhs)
        | Expr::Eq(lhs, rhs)
        | Expr::Lt(lhs, rhs)
        | Expr::Gt(lhs, rhs) => {
            apply_expr_effects(lhs, walk);
            apply_expr_effects(rhs, walk);
        }
        Expr::And(lhs, rhs) | Expr::Or(lhs, rhs) => {
            apply_expr_effects(lhs, walk);
            let skipped = walk.clone();
            let mut executed = skipped.clone();
            apply_expr_effects(rhs, &mut executed);
            join_branch_walks(walk, &skipped, &executed);
        }
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => apply_expr_effects(inner, walk),
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => {
            apply_expr_effects(condition, walk);
            let mut then_walk = walk.clone();
            apply_expr_effects(then_expr, &mut then_walk);
            let mut else_walk = walk.clone();
            apply_expr_effects(else_expr, &mut else_walk);
            join_branch_walks(walk, &then_walk, &else_walk);
        }
        Expr::Match {
            value,
            arms,
            default,
            ..
        } => {
            apply_expr_effects(value, walk);
            let mut branches = Vec::new();
            for (_, arm) in arms {
                let mut branch = walk.clone();
                apply_expr_effects(arm, &mut branch);
                branches.push(branch);
            }
            let mut default_branch = walk.clone();
            apply_expr_effects(default, &mut default_branch);
            branches.push(default_branch);
            let mut merged = branches.remove(0);
            for branch in branches {
                let previous = merged.clone();
                join_branch_walks(&mut merged, &previous, &branch);
            }
            *walk = merged;
        }
        Expr::Block { stmts, expr } => {
            let mut nested = walk.clone();
            bind_stmts(stmts, &mut nested);
            apply_expr_effects(expr, &mut nested);
            copy_outer_callable_state(walk, &nested);
        }
        Expr::ResultConstruct { payload, .. } => apply_expr_effects(payload, walk),
        Expr::ResultQuery { value, .. } => apply_expr_effects(value, walk),
        Expr::ResultTry { value, .. } => apply_expr_effects(value, walk),
        Expr::ResultConvert { value, .. } => apply_expr_effects(value, walk),
        Expr::ResultMatch {
            value,
            ok_expr,
            err_expr,
            ..
        } => {
            apply_expr_effects(value, walk);
            let mut ok_walk = walk.clone();
            apply_expr_effects(ok_expr, &mut ok_walk);
            let mut err_walk = walk.clone();
            apply_expr_effects(err_expr, &mut err_walk);
            join_branch_walks(walk, &ok_walk, &err_walk);
        }
        Expr::ResultMethod {
            receiver, argument, ..
        } => {
            apply_expr_effects(receiver, walk);
            apply_expr_effects(argument, walk);
        }
        Expr::OptionMethod {
            receiver, argument, ..
        } => {
            apply_expr_effects(receiver, walk);
            apply_expr_effects(argument, walk);
        }
        Expr::OptionConstruct { payload, .. } => {
            if let Some(payload) = payload {
                apply_expr_effects(payload, walk);
            }
        }
        Expr::OptionMatch {
            value,
            some_expr,
            none_expr,
            ..
        } => {
            apply_expr_effects(value, walk);
            let mut some_walk = walk.clone();
            apply_expr_effects(some_expr, &mut some_walk);
            let mut none_walk = walk.clone();
            apply_expr_effects(none_expr, &mut none_walk);
            join_branch_walks(walk, &some_walk, &none_walk);
        }
    }
}

fn collect_stmt_list_writes(stmts: &[Stmt], written: &mut HashSet<LocalSlot>) {
    for stmt in stmts {
        collect_stmt_writes(stmt, written);
    }
}

fn collect_stmt_writes(stmt: &Stmt, written: &mut HashSet<LocalSlot>) {
    match stmt {
        Stmt::Noop { .. }
        | Stmt::FuncDecl { .. }
        | Stmt::Break { .. }
        | Stmt::Continue { .. }
        | Stmt::ClosureLet { .. } => {}
        Stmt::Let { index, expr, .. } => {
            written.insert(*index);
            collect_expr_writes(expr, written);
        }
        Stmt::Assign { index, expr, .. } => {
            written.insert(*index);
            collect_expr_writes(expr, written);
        }
        Stmt::Expr { expr, .. } => collect_expr_writes(expr, written),
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_expr_writes(condition, written);
            collect_stmt_list_writes(then_branch, written);
            collect_stmt_list_writes(else_branch, written);
        }
        Stmt::For {
            init,
            condition,
            post,
            body,
            ..
        } => {
            collect_stmt_writes(init, written);
            collect_expr_writes(condition, written);
            collect_stmt_writes(post, written);
            collect_stmt_list_writes(body, written);
        }
        Stmt::While {
            condition, body, ..
        } => {
            collect_expr_writes(condition, written);
            collect_stmt_list_writes(body, written);
        }
        Stmt::Drop { index, .. } => {
            written.insert(*index);
        }
    }
}

fn collect_expr_writes(expr: &Expr, written: &mut HashSet<LocalSlot>) {
    match expr {
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_)
        | Expr::FunctionRef(_, _)
        | Expr::ModuleFunctionRef(_, _)
        | Expr::UnresolvedFunctionRef { .. }
        | Expr::Var(_)
        | Expr::MoveVar(_)
        | Expr::MoveField { .. }
        | Expr::MoveIndex { .. }
        | Expr::Closure(_) => {}
        Expr::OptionalGet { container, key, .. } => {
            collect_expr_writes(container, written);
            collect_expr_writes(key, written);
        }
        Expr::OptionUnwrapOr {
            value, fallback, ..
        } => {
            collect_expr_writes(value, written);
            collect_expr_writes(fallback, written);
        }
        Expr::Call(_, _, args, _, _)
        | Expr::ModuleCall(_, _, args, _)
        | Expr::LocalCall(_, _, args, _) => {
            for argument in args {
                collect_expr_writes(argument, written);
            }
        }
        Expr::ClosureCall(_, args) => {
            for argument in args {
                collect_expr_writes(argument, written);
            }
        }
        Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs)
        | Expr::Div(lhs, rhs)
        | Expr::Mod(lhs, rhs)
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::Eq(lhs, rhs)
        | Expr::Lt(lhs, rhs)
        | Expr::Gt(lhs, rhs) => {
            collect_expr_writes(lhs, written);
            collect_expr_writes(rhs, written);
        }
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => collect_expr_writes(inner, written),
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => {
            collect_expr_writes(condition, written);
            collect_expr_writes(then_expr, written);
            collect_expr_writes(else_expr, written);
        }
        Expr::Match {
            value,
            arms,
            default,
            ..
        } => {
            collect_expr_writes(value, written);
            for (_, arm) in arms {
                collect_expr_writes(arm, written);
            }
            collect_expr_writes(default, written);
        }
        Expr::Block { stmts, expr } => {
            collect_stmt_list_writes(stmts, written);
            collect_expr_writes(expr, written);
        }
        Expr::ResultConstruct { payload, .. } => collect_expr_writes(payload, written),
        Expr::ResultQuery { value, .. } => collect_expr_writes(value, written),
        Expr::ResultTry { value, .. } => collect_expr_writes(value, written),
        Expr::ResultConvert { value, .. } => collect_expr_writes(value, written),
        Expr::ResultMatch {
            value,
            ok_expr,
            err_expr,
            ..
        } => {
            collect_expr_writes(value, written);
            collect_expr_writes(ok_expr, written);
            collect_expr_writes(err_expr, written);
        }
        Expr::ResultMethod {
            receiver, argument, ..
        } => {
            collect_expr_writes(receiver, written);
            collect_expr_writes(argument, written);
        }
        Expr::OptionMethod {
            receiver, argument, ..
        } => {
            collect_expr_writes(receiver, written);
            collect_expr_writes(argument, written);
        }
        Expr::OptionConstruct { payload, .. } => {
            if let Some(payload) = payload {
                collect_expr_writes(payload, written);
            }
        }
        Expr::OptionMatch {
            value,
            some_expr,
            none_expr,
            ..
        } => {
            collect_expr_writes(value, written);
            collect_expr_writes(some_expr, written);
            collect_expr_writes(none_expr, written);
        }
    }
}

fn find_resource_capturing_closure(expr: &Expr, env: &Env) -> Option<TypeSchema> {
    match expr {
        Expr::Closure(closure) => closure.capture_copies.iter().find_map(|(source, _)| {
            env.slots
                .get(source)
                .filter(|schema| schema.contains_resource_with_named_types(&env.struct_schemas))
                .cloned()
        }),
        // An immediately invoked closure consumes its captures in the call.
        Expr::ClosureCall(closure, args) => {
            let _ = closure;
            args.iter()
                .find_map(|child| find_resource_capturing_closure(child, env))
        }
        Expr::Block { stmts, expr } => stmts
            .iter()
            .find_map(|stmt| stmt_resource_capturing_closure(stmt, env))
            .or_else(|| find_resource_capturing_closure(expr, env)),
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => [condition.as_ref(), then_expr, else_expr]
            .into_iter()
            .find_map(|child| find_resource_capturing_closure(child, env)),
        Expr::Match {
            value,
            arms,
            default,
            ..
        } => find_resource_capturing_closure(value, env)
            .or_else(|| {
                arms.iter()
                    .find_map(|(_, arm)| find_resource_capturing_closure(arm, env))
            })
            .or_else(|| find_resource_capturing_closure(default, env)),
        Expr::Call(_, _, args, _, _)
        | Expr::ModuleCall(_, _, args, _)
        | Expr::LocalCall(_, _, args, _) => args
            .iter()
            .find_map(|child| find_resource_capturing_closure(child, env)),
        Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs)
        | Expr::Div(lhs, rhs)
        | Expr::Mod(lhs, rhs)
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::Eq(lhs, rhs)
        | Expr::Lt(lhs, rhs)
        | Expr::Gt(lhs, rhs) => find_resource_capturing_closure(lhs, env)
            .or_else(|| find_resource_capturing_closure(rhs, env)),
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => find_resource_capturing_closure(inner, env),
        Expr::ResultConstruct { payload, .. } => find_resource_capturing_closure(payload, env),
        Expr::ResultQuery { value, .. } => find_resource_capturing_closure(value, env),
        Expr::ResultTry { value, .. } => find_resource_capturing_closure(value, env),
        Expr::ResultConvert { value, .. } => find_resource_capturing_closure(value, env),
        Expr::ResultMatch {
            value,
            ok_expr,
            err_expr,
            ..
        } => find_resource_capturing_closure(value, env)
            .or_else(|| find_resource_capturing_closure(ok_expr, env))
            .or_else(|| find_resource_capturing_closure(err_expr, env)),
        Expr::ResultMethod {
            receiver, argument, ..
        } => find_resource_capturing_closure(receiver, env)
            .or_else(|| find_resource_capturing_closure(argument, env)),
        Expr::OptionMethod {
            receiver, argument, ..
        } => find_resource_capturing_closure(receiver, env)
            .or_else(|| find_resource_capturing_closure(argument, env)),
        Expr::OptionConstruct { payload, .. } => payload
            .as_deref()
            .and_then(|payload| find_resource_capturing_closure(payload, env)),
        Expr::OptionMatch {
            value,
            some_expr,
            none_expr,
            ..
        } => find_resource_capturing_closure(value, env)
            .or_else(|| find_resource_capturing_closure(some_expr, env))
            .or_else(|| find_resource_capturing_closure(none_expr, env)),
        Expr::OptionalGet { container, key, .. } => find_resource_capturing_closure(container, env)
            .or_else(|| find_resource_capturing_closure(key, env)),
        Expr::OptionUnwrapOr {
            value, fallback, ..
        } => find_resource_capturing_closure(value, env)
            .or_else(|| find_resource_capturing_closure(fallback, env)),
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::String(_)
        | Expr::Bytes(_)
        | Expr::FunctionRef(_, _)
        | Expr::ModuleFunctionRef(_, _)
        | Expr::UnresolvedFunctionRef { .. }
        | Expr::Var(_)
        | Expr::MoveVar(_)
        | Expr::MoveField { .. }
        | Expr::MoveIndex { .. } => None,
    }
}

fn stmt_resource_capturing_closure(stmt: &Stmt, env: &Env) -> Option<TypeSchema> {
    match stmt {
        Stmt::Noop { .. }
        | Stmt::FuncDecl { .. }
        | Stmt::Break { .. }
        | Stmt::Continue { .. }
        | Stmt::Drop { .. } => None,
        Stmt::Let { expr, .. } | Stmt::Assign { expr, .. } | Stmt::Expr { expr, .. } => {
            find_resource_capturing_closure(expr, env)
        }
        Stmt::ClosureLet { closure, .. } => closure
            .capture_copies
            .iter()
            .find_map(|(source, _)| {
                env.slots
                    .get(source)
                    .filter(|schema| schema.contains_resource_with_named_types(&env.struct_schemas))
                    .cloned()
            })
            .or_else(|| find_resource_capturing_closure(&closure.body, env)),
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            ..
        } => find_resource_capturing_closure(condition, env)
            .or_else(|| {
                then_branch
                    .iter()
                    .find_map(|nested| stmt_resource_capturing_closure(nested, env))
            })
            .or_else(|| {
                else_branch
                    .iter()
                    .find_map(|nested| stmt_resource_capturing_closure(nested, env))
            }),
        Stmt::For {
            init,
            condition,
            post,
            body,
            ..
        } => stmt_resource_capturing_closure(init, env)
            .or_else(|| find_resource_capturing_closure(condition, env))
            .or_else(|| stmt_resource_capturing_closure(post, env))
            .or_else(|| {
                body.iter()
                    .find_map(|nested| stmt_resource_capturing_closure(nested, env))
            }),
        Stmt::While {
            condition, body, ..
        } => find_resource_capturing_closure(condition, env).or_else(|| {
            body.iter()
                .find_map(|nested| stmt_resource_capturing_closure(nested, env))
        }),
    }
}

fn resolve_construct(
    ok: bool,
    payload: &mut Expr,
    result_schema: &mut TypeSchema,
    span: Span,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    let explicit = match result_schema {
        TypeSchema::Result { .. } => Some(result_schema.clone()),
        _ => None,
    };
    let expected_schema = match (expected, explicit.as_ref()) {
        (Some(expected_schema @ TypeSchema::Result { .. }), Some(explicit_schema)) => {
            if !result_branches_partially_compatible(expected_schema, explicit_schema) {
                return Err(result_error(
                    span,
                    format!(
                        "Result::{} explicit schema does not match the expected Result schema",
                        ctor_name(ok)
                    ),
                ));
            }
            expected_schema.clone()
        }
        (Some(expected_schema @ TypeSchema::Result { .. }), None) => expected_schema.clone(),
        (Some(other), _) => {
            return Err(result_error(
                span,
                format!("Result::{} is not a value of type {other:?}", ctor_name(ok)),
            ));
        }
        (None, Some(explicit_schema)) => explicit_schema.clone(),
        (None, None) => {
            return Err(result_error(
                span,
                format!(
                    "Result::{} needs an explicit Result<T, E> annotation for the inactive branch",
                    ctor_name(ok)
                ),
            ));
        }
    };
    let expected_branches = branch_schemas(&expected_schema).expect("driver matched Result");
    let explicit_branches = explicit.as_ref().and_then(branch_schemas);
    let (expected_active, expected_inactive) = if ok {
        (&expected_branches.0, &expected_branches.1)
    } else {
        (&expected_branches.1, &expected_branches.0)
    };
    let (explicit_active, explicit_inactive) = match &explicit_branches {
        Some((ok_branch, err_branch)) if ok => (Some(ok_branch), Some(err_branch)),
        Some((ok_branch, err_branch)) => (Some(err_branch), Some(ok_branch)),
        None => (None, None),
    };
    // A branch that is `Unknown` in the expectation is not a constraint; the
    // explicit schema or the payload itself supplies it. This is what lets a
    // method's fixed branch (for example `and_then`'s receiver error type)
    // contextualize a constructor inside a callback while the free branch
    // stays inferred.
    let concrete_branch = |expected_branch: &TypeSchema,
                           explicit_branch: Option<&TypeSchema>|
     -> Option<TypeSchema> {
        if !matches!(expected_branch, TypeSchema::Unknown) {
            return Some(expected_branch.clone());
        }
        explicit_branch
            .filter(|branch| !matches!(branch, TypeSchema::Unknown))
            .cloned()
    };
    let active_schema = match concrete_branch(expected_active, explicit_active) {
        Some(active_schema) => active_schema,
        None => {
            resolve_expr(payload, None, env)?;
            let actual = authoritative_schema(payload, env).ok_or_else(|| {
                result_error(
                    span,
                    format!("Result::{} payload type is unresolved", ctor_name(ok)),
                )
            })?;
            if schema_contains_unknown(&actual) {
                return Err(result_error(
                    span,
                    format!("Result::{} payload type is unresolved", ctor_name(ok)),
                ));
            }
            let inactive_schema = concrete_branch(expected_inactive, explicit_inactive)
                .unwrap_or(TypeSchema::Unknown);
            *result_schema = if ok {
                TypeSchema::Result {
                    ok: Box::new(actual),
                    err: Box::new(inactive_schema),
                }
            } else {
                TypeSchema::Result {
                    ok: Box::new(inactive_schema),
                    err: Box::new(actual),
                }
            };
            return Ok(());
        }
    };
    resolve_expr(payload, Some(&active_schema), env)?;
    if let Err(detail) = super::typing::check_result_payload(
        &env.function_list,
        &env.function_impls,
        &env.struct_schemas,
        payload,
        &active_schema,
        &env.slots,
    ) {
        return Err(result_error(
            span,
            format!("Result::{} payload: {detail}", ctor_name(ok)),
        ));
    }
    let inactive_schema =
        concrete_branch(expected_inactive, explicit_inactive).unwrap_or(TypeSchema::Unknown);
    *result_schema = if ok {
        TypeSchema::Result {
            ok: Box::new(active_schema),
            err: Box::new(inactive_schema),
        }
    } else {
        TypeSchema::Result {
            ok: Box::new(inactive_schema),
            err: Box::new(active_schema),
        }
    };
    Ok(())
}

fn result_branches_partially_compatible(expected: &TypeSchema, explicit: &TypeSchema) -> bool {
    let (Some((expected_ok, expected_err)), Some((explicit_ok, explicit_err))) =
        (branch_schemas(expected), branch_schemas(explicit))
    else {
        return false;
    };
    branch_partially_compatible(&expected_ok, &explicit_ok)
        && branch_partially_compatible(&expected_err, &explicit_err)
}

fn branch_partially_compatible(expected: &TypeSchema, explicit: &TypeSchema) -> bool {
    matches!(expected, TypeSchema::Unknown) || expected == explicit
}

// Each Result arm keeps its binding and expression explicit. The remaining
// arguments are the scrutinee, its schema, the span, the expected type, and env.
#[allow(clippy::too_many_arguments)]
fn resolve_match(
    value: &mut Expr,
    ok_binding: Option<LocalSlot>,
    ok_expr: &mut Expr,
    err_binding: Option<LocalSlot>,
    err_expr: &mut Expr,
    scrutinee_schema: &mut TypeSchema,
    span: Span,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    resolve_expr(value, None, env)?;
    let schema = authoritative_schema(value, env)
        .ok_or_else(|| result_error(span, "match scrutinee must be a Result<T, E>".to_string()))?;
    let TypeSchema::Result { ok, err } = &schema else {
        return Err(result_error(
            span,
            format!("match scrutinee has type {schema:?}, expected Result<T, E>"),
        ));
    };
    *scrutinee_schema = schema.clone();
    let saved = env.slots.clone();
    if let Some(slot) = ok_binding {
        env.slots.insert(slot, ok.as_ref().clone());
    }
    resolve_expr(ok_expr, expected, env)?;
    env.slots = saved.clone();
    if let Some(slot) = err_binding {
        env.slots.insert(slot, err.as_ref().clone());
    }
    resolve_expr(err_expr, expected, env)?;
    env.slots = saved;
    Ok(())
}

fn resolve_try(
    value: &mut Expr,
    operand_schema: &mut TypeSchema,
    return_schema: &mut TypeSchema,
    span: Span,
    env: &mut Env,
) -> Result<(), CompileError> {
    resolve_expr(value, None, env)?;
    let operand = match operand_schema_of(value, env) {
        Some(operand) => operand,
        None if is_unresolved_option_producer(value) => {
            // The Option resolver types Option constructors/matches and
            // shared combinator methods after this pass.
            return Ok(());
        }
        None => {
            return Err(result_error(
                span,
                "? operand must be Result<T, E> or a logical Option<T>, found an untyped value"
                    .to_string(),
            ));
        }
    };
    let (operand_ok, operand_err) = match &operand {
        TypeSchema::Result { ok, err } => ((**ok).clone(), (**err).clone()),
        TypeSchema::Option(inner) => {
            // Option<Result> is not a Result operand and not a scalar Option
            // propagation. Reject at the '?' so the caller unwraps first.
            if matches!(inner.as_ref(), TypeSchema::Result { .. }) {
                return Err(result_error(
                    span,
                    "? operand must be Result<T, E>, not Option<Result<T, E>>; unwrap the Option before ?"
                        .to_string(),
                ));
            }
            // Scalar Option propagation is owned by the Option resolver.
            return Ok(());
        }
        other => {
            return Err(result_error(
                span,
                format!(
                    "? operand must be Result<T, E> or a logical Option<T>, found {}",
                    render_schema(other)
                ),
            ));
        }
    };
    let function_return = env.lexical_return.clone().ok_or_else(|| {
        result_error(
            span,
            "? requires the enclosing function to return Result<U, E>".to_string(),
        )
    })?;
    let function_err = match &function_return {
        TypeSchema::Result { err, .. } => (**err).clone(),
        other => {
            return Err(result_error(
                span,
                format!(
                    "? requires the enclosing function to return Result<U, E>, found {}",
                    render_schema(other)
                ),
            ));
        }
    };
    if operand_err != function_err {
        return Err(result_error(
            span,
            format!(
                "? error type {} is not {}",
                render_schema(&operand_err),
                render_schema(&function_err)
            ),
        ));
    }
    *operand_schema = TypeSchema::Result {
        ok: Box::new(operand_ok),
        err: Box::new(operand_err),
    };
    *return_schema = function_return;
    Ok(())
}

fn is_unresolved_option_producer(expr: &Expr) -> bool {
    match expr {
        Expr::OptionConstruct { .. } | Expr::OptionMatch { .. } | Expr::OptionMethod { .. } => true,
        Expr::ResultMethod { .. } => true,
        Expr::Block { expr, .. } => is_unresolved_option_producer(expr),
        Expr::IfElse {
            then_expr,
            else_expr,
            ..
        } => is_unresolved_option_producer(then_expr) || is_unresolved_option_producer(else_expr),
        Expr::Match { arms, default, .. } => {
            arms.iter()
                .any(|(_, arm)| is_unresolved_option_producer(arm))
                || is_unresolved_option_producer(default)
        }
        _ => false,
    }
}

fn operand_schema_of(expr: &Expr, env: &Env) -> Option<TypeSchema> {
    if let Some(schema) = authoritative_schema(expr, env) {
        return Some(schema);
    }
    match expr {
        Expr::Call(index, type_args, _, resolution, _) => {
            if let Some(resolved) = resolution.as_deref() {
                return Some(resolved.return_type.clone());
            }
            let function = env.functions.get(index)?;
            Some(substitute_schema(
                function.return_schema.clone()?,
                &function.type_params,
                type_args,
            ))
        }
        Expr::LocalCall(slot, type_args, _, _) => {
            let schema = env.slots.get(slot).cloned()?;
            callable_result_schema(&schema, type_args)
        }
        Expr::ModuleCall(symbol, type_args, _, _) => {
            let function = env
                .function_list
                .iter()
                .find(|function| function.symbol == Some(*symbol))?;
            Some(substitute_schema(
                function.return_schema.clone()?,
                &function.type_params,
                type_args,
            ))
        }
        _ => None,
    }
}

fn callable_result_schema(schema: &TypeSchema, _type_args: &[TypeSchema]) -> Option<TypeSchema> {
    match schema {
        TypeSchema::Callable { result, .. } => Some((**result).clone()),
        _ => None,
    }
}

fn substitute_schema(schema: TypeSchema, params: &[String], args: &[TypeSchema]) -> TypeSchema {
    if params.is_empty() || args.is_empty() {
        return schema;
    }
    let bindings: Vec<(&str, &TypeSchema)> = params
        .iter()
        .zip(args.iter())
        .map(|(name, schema)| (name.as_str(), schema))
        .collect();
    substitute_schema_bindings(schema, &bindings)
}

fn substitute_schema_bindings(schema: TypeSchema, bindings: &[(&str, &TypeSchema)]) -> TypeSchema {
    match schema {
        TypeSchema::GenericParam(name) => bindings
            .iter()
            .find(|(param, _)| *param == name)
            .map(|(_, replacement)| (*replacement).clone())
            .unwrap_or(TypeSchema::GenericParam(name)),
        TypeSchema::Result { ok, err } => TypeSchema::Result {
            ok: Box::new(substitute_schema_bindings(*ok, bindings)),
            err: Box::new(substitute_schema_bindings(*err, bindings)),
        },
        TypeSchema::Optional(inner) => {
            TypeSchema::Optional(Box::new(substitute_schema_bindings(*inner, bindings)))
        }
        TypeSchema::Array(inner) => {
            TypeSchema::Array(Box::new(substitute_schema_bindings(*inner, bindings)))
        }
        TypeSchema::Map(inner) => {
            TypeSchema::Map(Box::new(substitute_schema_bindings(*inner, bindings)))
        }
        TypeSchema::Named(name, args) => TypeSchema::Named(
            name,
            args.into_iter()
                .map(|schema| substitute_schema_bindings(schema, bindings))
                .collect(),
        ),
        TypeSchema::Callable { params, result } => TypeSchema::Callable {
            params: params
                .into_iter()
                .map(|schema| substitute_schema_bindings(schema, bindings))
                .collect(),
            result: Box::new(substitute_schema_bindings(*result, bindings)),
        },
        other => other,
    }
}

pub(crate) fn render_schema(schema: &TypeSchema) -> String {
    super::typing::render_schema_label(schema)
}

fn authoritative_schema(expr: &Expr, env: &Env) -> Option<TypeSchema> {
    infer_schema(expr, env)
        .or_else(|| {
            super::typing::infer_value_schema(
                &env.function_list,
                &env.function_impls,
                &env.struct_schemas,
                expr,
                &env.slots,
            )
        })
        .filter(|schema| !matches!(schema, TypeSchema::Unknown))
}

fn resolve_closure(
    closure: &mut ClosureExpr,
    expected: Option<&TypeSchema>,
    env: &mut Env,
) -> Result<(), CompileError> {
    let (param_schemas, expected_return) = match expected {
        Some(TypeSchema::Callable { params, result }) => {
            (Some(params.as_slice()), Some(result.as_ref()))
        }
        other => (None, other),
    };
    let nested = super::typing::contextual_callable_slot_schemas(
        &env.function_list,
        &env.function_impls,
        &env.struct_schemas,
        &env.slots,
        &closure.param_slots,
        param_schemas,
        &closure.capture_copies,
    );
    let saved = std::mem::replace(&mut env.slots, nested);
    let saved_defs = env.local_defs.clone();
    let saved_volatile = std::mem::take(&mut env.volatile_sources);
    let saved_return = env.lexical_return.clone();
    env.lexical_return = match expected_return {
        Some(schema @ TypeSchema::Result { .. }) => Some(schema.clone()),
        _ => None,
    };
    let resolved = resolve_expr(&mut closure.body, expected_return, env);
    let body_volatile = std::mem::replace(&mut env.volatile_sources, saved_volatile);
    env.slots = saved;
    env.local_defs = saved_defs;
    env.lexical_return = saved_return;
    if resolved.is_ok() {
        let mut written = HashSet::new();
        collect_expr_writes(&closure.body, &mut written);
        written.extend(body_volatile);
        let sources: HashSet<LocalSlot> = closure
            .capture_copies
            .iter()
            .filter(|(_, captured)| written.contains(captured))
            .map(|(source, _)| *source)
            .collect();
        mark_env_volatile_sources(env, sources);
    }
    resolved
}

fn require_result_schema(
    schema: Option<&TypeSchema>,
    span: Span,
    site: &str,
) -> Result<(), CompileError> {
    match schema {
        Some(TypeSchema::Result { .. }) => Ok(()),
        Some(other) => Err(result_error(
            span,
            format!("{site} requires Result<T, E>, found {other:?}"),
        )),
        None => Err(result_error(
            span,
            format!("{site} requires a Result<T, E> value"),
        )),
    }
}

fn infer_schema(expr: &Expr, env: &Env) -> Option<TypeSchema> {
    match expr {
        Expr::Null => Some(TypeSchema::Null),
        Expr::Int(_) => Some(TypeSchema::Int),
        Expr::Float(_) => Some(TypeSchema::Float),
        Expr::Bool(_) | Expr::ResultQuery { .. } => Some(TypeSchema::Bool),
        Expr::String(_) => Some(TypeSchema::String),
        Expr::Bytes(_) => Some(TypeSchema::Bytes),
        Expr::Var(slot) | Expr::MoveVar(slot) => env.slots.get(slot).cloned(),
        Expr::ResultConstruct { result_schema, .. } => Some(result_schema.clone()),
        Expr::Add(lhs, rhs) | Expr::Sub(lhs, rhs) | Expr::Mul(lhs, rhs) => {
            match (infer_schema(lhs, env), infer_schema(rhs, env)) {
                (Some(TypeSchema::Int), Some(TypeSchema::Int)) => Some(TypeSchema::Int),
                (Some(TypeSchema::Float), Some(TypeSchema::Float | TypeSchema::Int))
                | (Some(TypeSchema::Int), Some(TypeSchema::Float)) => Some(TypeSchema::Float),
                _ => None,
            }
        }
        Expr::Block { expr, .. } => infer_schema(expr, env),
        Expr::IfElse {
            then_expr,
            else_expr,
            ..
        } => {
            let then_schema = infer_schema(then_expr, env)?;
            let else_schema = infer_schema(else_expr, env)?;
            if then_schema == else_schema {
                Some(then_schema)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn ctor_name(ok: bool) -> &'static str {
    if ok { "Ok" } else { "Err" }
}

fn result_error(span: Span, detail: String) -> CompileError {
    CompileError::StrictTypingRequired {
        line: None,
        source_name: None,
        detail,
        span: Some(span),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ValueType;
    use crate::compiler::{CompileError, ModuleId, SymbolId};

    fn result_int_string() -> TypeSchema {
        TypeSchema::Result {
            ok: Box::new(TypeSchema::Int),
            err: Box::new(TypeSchema::String),
        }
    }

    fn ir_with(stmts: Vec<Stmt>, functions: Vec<FunctionDecl>) -> FrontendIr {
        FrontendIr {
            stmts,
            locals: 0,
            local_bindings: Vec::new(),
            struct_schemas: HashMap::new(),
            unknown_type_spans: Vec::new(),
            functions,
            function_impls: HashMap::new(),
            stmt_sources: Vec::new(),
            function_sources: HashMap::new(),
            use_declarations: Vec::new(),
            implicit_extern_names: Vec::new(),
            host_api_metadata: None,
            semantic_index: None,
            parsed_semantic_index: None,
            guest_type_declared_names: HashMap::new(),
            catalog_visibility: None,
            lexer_tokens: Vec::new(),
        }
    }

    fn constructor(ok: bool, payload: Expr) -> Expr {
        Expr::ResultConstruct {
            ok,
            payload: Box::new(payload),
            result_schema: TypeSchema::Unknown,
            span: Span::new(0, 0, 1),
            semantic_id: None,
        }
    }

    #[test]
    fn module_call_formal_fills_result_constructor_before_merge() {
        let symbol = SymbolId {
            module: ModuleId(1),
            index: 0,
        };
        let mut ir = ir_with(
            vec![Stmt::Expr {
                expr: Expr::ModuleCall(
                    symbol,
                    Vec::new(),
                    vec![constructor(true, Expr::Int(6))],
                    None,
                ),
                line: 1,
            }],
            vec![FunctionDecl {
                name: "take".to_string(),
                arity: 1,
                index: 0,
                args: vec!["value".to_string()],
                arg_schemas: vec![Some(result_int_string())],
                return_schema: Some(TypeSchema::Int),
                type_params: Vec::new(),
                exported: true,
                return_type: ValueType::Int,
                symbol: Some(symbol),
            }],
        );
        resolve_result_types(&mut ir, &[])
            .expect("formal Result schema should fill the constructor");
        let Stmt::Expr {
            expr: Expr::ModuleCall(_, _, args, _),
            ..
        } = &ir.stmts[0]
        else {
            panic!("module call should remain until merge");
        };
        let Expr::ResultConstruct { result_schema, .. } = &args[0] else {
            panic!("argument should stay a constructor");
        };
        assert!(matches!(result_schema, TypeSchema::Result { .. }));
    }

    #[test]
    fn module_call_wrong_payload_is_rejected_from_formal() {
        let symbol = SymbolId {
            module: ModuleId(1),
            index: 0,
        };
        let mut ir = ir_with(
            vec![Stmt::Expr {
                expr: Expr::ModuleCall(
                    symbol,
                    Vec::new(),
                    vec![constructor(true, Expr::String("no".to_string()))],
                    None,
                ),
                line: 1,
            }],
            vec![FunctionDecl {
                name: "take".to_string(),
                arity: 1,
                index: 0,
                args: vec!["value".to_string()],
                arg_schemas: vec![Some(result_int_string())],
                return_schema: Some(TypeSchema::Int),
                type_params: Vec::new(),
                exported: true,
                return_type: ValueType::Int,
                symbol: Some(symbol),
            }],
        );
        let error = resolve_result_types(&mut ir, &[]).expect_err("wrong payload must be rejected");
        let CompileError::StrictTypingRequired { detail, .. } = error else {
            panic!("unexpected error {error:?}");
        };
        assert!(
            (detail.contains("schema") || detail.contains("assigned") || detail.contains("string"))
                && !detail.contains("inactive branch"),
            "{detail}"
        );
    }

    fn callable_int_schema() -> TypeSchema {
        TypeSchema::Callable {
            params: vec![TypeSchema::Int],
            result: Box::new(TypeSchema::Int),
        }
    }

    fn callable_source_env(source: LocalSlot, captured: LocalSlot) -> Env {
        let mut slots = HashMap::new();
        slots.insert(source, callable_int_schema());
        slots.insert(captured, callable_int_schema());
        let mut local_defs = HashMap::new();
        local_defs.insert(
            source,
            LocalDefinition {
                capture: TemporaryCallableCapture::Free,
                target: None,
                slots: slots.clone(),
            },
        );
        Env {
            declaration_schemas: slots.clone(),
            slots,
            functions: HashMap::new(),
            function_list: Vec::new(),
            function_impls: HashMap::new(),
            struct_schemas: HashMap::new(),
            local_defs,
            volatile_sources: HashSet::new(),
            lexical_return: None,
        }
    }

    fn shared_writer_closure(source: LocalSlot, captured: LocalSlot) -> ClosureExpr {
        ClosureExpr {
            param_slots: Vec::new(),
            capture_copies: vec![(source, captured)],
            body: Box::new(Expr::Block {
                stmts: vec![Stmt::Assign {
                    kind: AssignmentKind::Set,
                    index: captured,
                    expr: Expr::FunctionRef(0, Vec::new()),
                    line: 1,
                }],
                expr: Box::new(Expr::Int(0)),
            }),
        }
    }

    fn capture_walk<'a>(env: &'a Env, source: LocalSlot) -> CaptureWalk<'a> {
        CaptureWalk {
            slots: env.slots.clone(),
            defs: env.local_defs.clone(),
            owned_locals: HashSet::from([source]),
            param_facts: HashMap::new(),
            volatile_sources: HashSet::new(),
            env,
        }
    }

    #[test]
    fn closure_call_entry_marks_shared_callable_source_volatile() {
        let source = 1;
        let captured = 2;
        let env = callable_source_env(source, captured);
        let mut walk = capture_walk(&env, source);
        let closure = shared_writer_closure(source, captured);
        apply_expr_effects(&Expr::ClosureCall(closure, Vec::new()), &mut walk);
        assert!(walk.volatile_sources.contains(&source));
        assert!(matches!(
            walk.defs.get(&source).map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Unknown)
        ));
        assert!(walk.defs[&source].target.is_none());
    }

    #[test]
    fn closure_let_entry_marks_shared_callable_source_volatile() {
        let source = 1;
        let captured = 2;
        let env = callable_source_env(source, captured);
        let mut walk = capture_walk(&env, source);
        let closure = shared_writer_closure(source, captured);
        bind_stmt(
            &Stmt::ClosureLet {
                line: 1,
                closure,
                expected_schema: None,
            },
            &mut walk,
        );
        assert!(walk.volatile_sources.contains(&source));
        assert!(matches!(
            walk.defs.get(&source).map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Unknown)
        ));
        assert!(walk.defs[&source].target.is_none());
    }

    #[test]
    fn nested_closure_capture_write_maps_back_to_outer_source() {
        let outer_source = 1;
        let outer_captured = 2;
        let inner_captured = 3;
        let env = callable_source_env(outer_source, outer_captured);
        let inner = shared_writer_closure(outer_captured, inner_captured);
        let outer = ClosureExpr {
            param_slots: Vec::new(),
            capture_copies: vec![(outer_source, outer_captured)],
            body: Box::new(Expr::Closure(inner)),
        };
        assert_eq!(
            closure_capture_targets(&outer, &env),
            HashSet::from([outer_source])
        );
    }

    #[test]
    fn named_function_capture_write_maps_back_to_source() {
        let source = 1;
        let captured = 2;
        let env = callable_source_env(source, captured);
        let implementation = FunctionImpl {
            param_slots: Vec::new(),
            capture_copies: vec![(source, captured)],
            body_stmts: vec![Stmt::Assign {
                kind: AssignmentKind::Set,
                index: captured,
                expr: Expr::FunctionRef(0, Vec::new()),
                line: 1,
            }],
            body_expr: Expr::Int(0),
            body_expr_line: 1,
        };
        assert_eq!(
            function_capture_targets(
                7,
                &Env {
                    function_impls: HashMap::from([(7, implementation)]),
                    ..env
                }
            ),
            HashSet::from([source])
        );
    }

    fn free_factory_decl(index: u16, arity: u8) -> FunctionDecl {
        FunctionDecl {
            name: format!("free_factory_{index}"),
            arity,
            index,
            args: (0..arity).map(|offset| format!("arg{offset}")).collect(),
            arg_schemas: (0..arity).map(|_| Some(callable_int_schema())).collect(),
            return_schema: Some(callable_int_schema()),
            type_params: Vec::new(),
            exported: false,
            return_type: ValueType::Callable,
            symbol: None,
        }
    }

    fn free_factory_impl() -> FunctionImpl {
        FunctionImpl {
            param_slots: Vec::new(),
            capture_copies: Vec::new(),
            body_stmts: Vec::new(),
            body_expr: Expr::Closure(ClosureExpr {
                param_slots: Vec::new(),
                capture_copies: Vec::new(),
                body: Box::new(Expr::Int(0)),
            }),
            body_expr_line: 1,
        }
    }

    #[test]
    fn diagnostic_walk_inherits_same_frame_volatile_sources() {
        let source = 1;
        let mut env = callable_source_env(source, 2);
        env.functions.insert(0, free_factory_decl(0, 0));
        env.function_list.push(free_factory_decl(0, 0));
        env.function_impls.insert(0, free_factory_impl());
        env.volatile_sources.insert(source);
        env.local_defs
            .insert(source, volatile_definition(&env.slots));
        let expr = Expr::Block {
            stmts: vec![Stmt::Assign {
                kind: AssignmentKind::Set,
                index: source,
                expr: Expr::FunctionRef(0, Vec::new()),
                line: 1,
            }],
            expr: Box::new(Expr::LocalCall(source, Vec::new(), Vec::new(), None)),
        };
        let capture = find_temporary_callable_capture(&expr, &env);
        assert!(
            matches!(capture, TemporaryCallableCapture::Unknown),
            "the diagnostic walk must keep the same-frame volatile source untrusted, got {capture:?}"
        );
    }

    #[test]
    fn named_callee_maps_caller_volatile_source_and_keeps_equal_id_param_fresh() {
        let source = 7;
        let captured = 20;
        let unrelated = 9;
        let mut env = callable_source_env(source, 2);
        env.slots.insert(unrelated, callable_int_schema());
        env.functions.insert(1, free_factory_decl(1, 0));
        env.function_list.push(free_factory_decl(1, 0));
        env.function_impls.insert(1, free_factory_impl());
        let mut caller = capture_walk(&env, source);
        caller.volatile_sources.insert(source);
        caller.volatile_sources.insert(unrelated);
        let function = free_factory_decl(0, 1);
        let implementation = FunctionImpl {
            param_slots: vec![unrelated],
            capture_copies: vec![(source, captured)],
            body_stmts: vec![
                Stmt::Assign {
                    kind: AssignmentKind::Set,
                    index: captured,
                    expr: Expr::FunctionRef(1, Vec::new()),
                    line: 1,
                },
                Stmt::Assign {
                    kind: AssignmentKind::Set,
                    index: unrelated,
                    expr: Expr::FunctionRef(1, Vec::new()),
                    line: 1,
                },
            ],
            body_expr: Expr::Int(0),
            body_expr_line: 1,
        };
        let callee = function_capture_walk(
            &function,
            &implementation,
            &[],
            &caller,
            &mut HashSet::new(),
            &mut HashSet::new(),
            0,
        );
        assert_eq!(
            callee.volatile_sources,
            HashSet::from([captured]),
            "only the actual capture pair may seed the callee frame"
        );
        assert!(matches!(
            callee
                .defs
                .get(&captured)
                .map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Unknown)
        ));
        assert!(callee.defs[&captured].target.is_none());
        assert!(matches!(
            callee
                .defs
                .get(&unrelated)
                .map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Free)
        ));
        assert!(matches!(
            callee.defs[&unrelated].target.as_deref(),
            Some(CallableTarget::Function(1))
        ));
    }

    #[test]
    fn closure_body_maps_caller_volatile_source_and_keeps_equal_id_param_fresh() {
        let source = 30;
        let captured = 31;
        let unrelated = 9;
        let mut env = callable_source_env(source, 2);
        env.slots.insert(unrelated, callable_int_schema());
        env.functions.insert(1, free_factory_decl(1, 0));
        env.function_list.push(free_factory_decl(1, 0));
        env.function_impls.insert(1, free_factory_impl());
        let mut caller = capture_walk(&env, source);
        caller.volatile_sources.insert(source);
        caller.volatile_sources.insert(unrelated);
        let stmts = vec![
            Stmt::Assign {
                kind: AssignmentKind::Set,
                index: captured,
                expr: Expr::FunctionRef(1, Vec::new()),
                line: 1,
            },
            Stmt::Assign {
                kind: AssignmentKind::Set,
                index: unrelated,
                expr: Expr::FunctionRef(1, Vec::new()),
                line: 1,
            },
        ];
        let closure = ClosureExpr {
            param_slots: vec![unrelated],
            capture_copies: vec![(source, captured)],
            body: Box::new(Expr::Block {
                stmts: stmts.clone(),
                expr: Box::new(Expr::Int(0)),
            }),
        };
        let mut nested = closure_body_walk(
            &closure,
            &caller.slots,
            &[],
            &caller,
            &mut HashSet::new(),
            &mut HashSet::new(),
            0,
        );
        assert_eq!(
            nested.volatile_sources,
            HashSet::from([captured]),
            "only the actual capture pair may seed the closure body frame"
        );
        bind_stmts(&stmts, &mut nested);
        assert!(matches!(
            nested
                .defs
                .get(&captured)
                .map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Unknown)
        ));
        assert!(nested.defs[&captured].target.is_none());
        assert!(matches!(
            nested
                .defs
                .get(&unrelated)
                .map(|definition| &definition.capture),
            Some(TemporaryCallableCapture::Free)
        ));
    }
}
