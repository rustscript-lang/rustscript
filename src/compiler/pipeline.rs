use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::HostImport;
use crate::host_api::HostApiCatalog;

use super::ReplLocalState;
use super::codegen::Compiler;
use super::frontends;
use super::ir::{
    Expr, FrontendIr, FunctionDecl, FunctionImpl, LocalSlot, SemanticIndex, Stmt, TypeSchema,
};
use super::linker::{ParsedUnit, merge_admission_units, merge_units};
use super::modules::ModuleGraph;
use super::semantic_model::SemanticModel;
use super::source_loader::{load_units_for_source_file, load_units_for_source_file_with_context};
use super::source_map::SourceMap;
use super::{
    CompileError, CompileSourceFileOptions, CompiledProgram, CompiledReplProgram, FrontendPolicy,
    FrontendTypedIr, ParseError, ReplLocalBinding, SourceError, SourceFlavor, SourcePathError,
    TypingMode, lifetime, materialization, parser, typing,
};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LocalDebugRange {
    pub(super) declared_line: Option<u32>,
    pub(super) last_line: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownInferredLocal {
    pub name: String,
    pub line: usize,
    pub span: Option<crate::compiler::source_map::Span>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InferredLocalTypeHint {
    pub source_name: Option<String>,
    pub name: String,
    pub inferred_type: String,
    pub declared_line: Option<u32>,
    pub last_line: Option<u32>,
    pub schema: Option<TypeSchema>,
    pub span: Option<crate::compiler::source_map::Span>,
}

#[derive(Clone, Copy, Debug)]
struct CompileBehavior {
    clear_dead_locals: bool,
    recover_host_errors: bool,
}

impl CompileBehavior {
    const DEFAULT: Self = Self {
        clear_dead_locals: true,
        recover_host_errors: false,
    };
    const ANALYZE: Self = Self {
        recover_host_errors: true,
        ..Self::DEFAULT
    };
    const REPL: Self = Self {
        clear_dead_locals: false,
        recover_host_errors: false,
    };
}

struct PreparedTypedUnits {
    ir: FrontendIr,
    type_info: typing::TypeInferenceResult,
    owned_ir: FrontendIr,
    sources: SourceMap,
    catalog: Arc<HostApiCatalog>,
    module_graph: Option<ModuleGraph>,
    analysis_errors: Vec<CompileError>,
    entry_local_types: Vec<typing::EntryLocalType>,
    capture_source_policies: HashMap<String, bool>,
}

#[derive(Clone, Copy, Default)]
struct EntryLocalContext<'a> {
    types: &'a [typing::EntryLocalType],
    availability: &'a [lifetime::EntryLocalAvailability],
}

struct UnitPreparation<'a> {
    behavior: CompileBehavior,
    module_graph: Option<ModuleGraph>,
    repl: Option<(&'a [ReplLocalBinding], &'a [String])>,
}

fn prepare_typed_units(
    units: Vec<ParsedUnit>,
    sources: SourceMap,
    policy: FrontendPolicy,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
    behavior: CompileBehavior,
    module_graph: Option<ModuleGraph>,
) -> Result<PreparedTypedUnits, SourcePathError> {
    prepare_typed_units_with_entry(
        units,
        sources,
        policy,
        flavor,
        options,
        UnitPreparation {
            behavior,
            module_graph,
            repl: None,
        },
    )
}

fn prepare_typed_units_with_entry(
    units: Vec<ParsedUnit>,
    sources: SourceMap,
    policy: FrontendPolicy,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
    preparation: UnitPreparation<'_>,
) -> Result<PreparedTypedUnits, SourcePathError> {
    let UnitPreparation {
        behavior,
        module_graph,
        repl,
    } = preparation;
    let diagnostic_path = units
        .iter()
        .find(|unit| !unit.parsed.unknown_type_spans.is_empty())
        .map(|unit| PathBuf::from(&unit.source_name));
    // Capture admission ownership before flattening. Source identity and policy
    // are independent of runtime reachability and of the root frontend.
    let mut owners = Vec::new();
    for unit in &units {
        let producer = if unit.module.0 == 0 {
            flavor
        } else {
            SourceFlavor::from_path_with_options(Path::new(&unit.source_name), options)?
        };
        let producer_policy = if unit.module.0 == 0 {
            policy
        } else {
            frontend_policy_for_flavor(producer, options)?
        };
        let plugin = options.source_plugin_for_flavor(producer);
        owners.push(TypedSourceOwner {
            source_id: unit.source_id,
            source_name: unit.source_name.clone(),
            policy: producer_policy,
            plugin,
        });
    }
    let has_semantic_only = units.iter().any(|unit| !unit.runtime_reachable);
    let runtime = has_semantic_only
        .then(|| merge_units(units.clone()))
        .transpose()?;
    let parsed = merge_admission_units(units)?;
    let entry_local_types = repl
        .map(|(locals, _)| build_entry_local_types(&parsed, locals))
        .unwrap_or_default();
    let entry_availability = repl
        .map(|(locals, moved)| build_entry_local_availability(&parsed, locals, moved))
        .unwrap_or_default();
    let entry = EntryLocalContext {
        types: &entry_local_types,
        availability: &entry_availability,
    };
    let (ir, type_info, admission_owned, analysis_errors) = prepare_owned_typed_ir(
        parsed, &owners, options, behavior, &sources, entry,
    )
    .map_err(|error| SourcePathError::SourceWithMap {
        error: preserve_strict_diagnostic_path(error, diagnostic_path.as_deref()),
        sources: sources.clone(),
    })?;
    let logical_scope = rss_source_scope(&owners);
    super::logical_boundary::reject_dynamic_host_output(&ir, &logical_scope).map_err(|error| {
        SourcePathError::SourceWithMap {
            error: SourceError::Compile(error),
            sources: sources.clone(),
        }
    })?;
    let (owned_ir, entry_local_types) = if let Some(runtime) = runtime {
        // Admission has already checked every source and invoked each hook once.
        // Link/codegen authority is independently restricted to Value paths.
        // Removing semantic-only units changes linked local-slot offsets. Seed
        // the runtime IR from its own binding table, never admission slot IDs.
        let runtime_types = repl
            .map(|(locals, _)| build_entry_local_types(&runtime, locals))
            .unwrap_or_default();
        let runtime_availability = repl
            .map(|(locals, moved)| build_entry_local_availability(&runtime, locals, moved))
            .unwrap_or_default();
        let (mut runtime, error, runtime_rejections) =
            typing::legalize_for_admission(runtime, TypingMode::DynamicHints, &runtime_types);
        if error.is_none() {
            super::result::resolve_result_types(&mut runtime, &runtime_types).map_err(|error| {
                SourcePathError::SourceWithMap {
                    error: SourceError::Compile(error),
                    sources: sources.clone(),
                }
            })?;
            super::option::resolve_option_types(&mut runtime, &runtime_types).map_err(|error| {
                SourcePathError::SourceWithMap {
                    error: SourceError::Compile(error),
                    sources: sources.clone(),
                }
            })?;
            super::logical_boundary::lower_logical_print(
                &mut runtime,
                TypingMode::DynamicHints,
                &runtime_types,
                &logical_scope,
            )
            .map_err(|error| SourcePathError::SourceWithMap {
                error: SourceError::Compile(error),
                sources: sources.clone(),
            })?;
        }
        if !behavior.recover_host_errors
            && let Some(error) = error
        {
            return Err(SourcePathError::SourceWithMap {
                error: SourceError::Compile(error),
                sources,
            });
        }
        let facts = typing::infer_types(&runtime, TypingMode::DynamicHints, &runtime_types);
        typing::classify_map_stores(
            &mut runtime,
            TypingMode::DynamicHints,
            &runtime_types,
            rss_map_store_scope(&owners),
        )
        .map_err(typing::map_admission_source_error)
        .map_err(|error| SourcePathError::SourceWithMap {
            error,
            sources: sources.clone(),
        })?;
        let owned = enforce_owned_sources(
            runtime,
            &facts,
            &owners,
            behavior,
            &sources,
            &runtime_availability,
            &runtime_rejections,
        )
        .map_err(|error| SourcePathError::SourceWithMap {
            error: SourceError::Parse(error),
            sources: sources.clone(),
        })?;
        (owned, runtime_types)
    } else {
        (admission_owned, entry_local_types)
    };
    let catalog = options
        .host_api_catalog()
        .cloned()
        .unwrap_or_else(default_analyze_catalog);
    Ok(PreparedTypedUnits {
        ir,
        type_info,
        owned_ir,
        sources,
        catalog,
        module_graph,
        analysis_errors,
        entry_local_types,
        capture_source_policies: owners
            .iter()
            .map(|owner| (owner.source_name.clone(), owner.policy.ownership_checking))
            .collect(),
    })
}

fn preserve_strict_diagnostic_path(
    error: SourceError,
    diagnostic_path: Option<&Path>,
) -> SourceError {
    match (error, diagnostic_path) {
        (SourceError::Parse(mut parse), Some(path))
            if parse.code.as_deref() == Some("E_STRICT_UNKNOWN_TYPE") =>
        {
            parse.message = format!("{}: {}", path.display(), parse.message);
            SourceError::Parse(parse)
        }
        (error, _) => error,
    }
}

fn prepare_typed_ir(
    parsed: FrontendIr,
    policy: FrontendPolicy,
    options: &CompileSourceFileOptions,
    behavior: CompileBehavior,
    plugin: Option<&dyn super::SourcePlugin>,
    sources: &SourceMap,
) -> Result<(FrontendIr, typing::TypeInferenceResult, FrontendIr), SourceError> {
    let owners = [TypedSourceOwner {
        source_id: 0,
        source_name: String::new(),
        policy,
        plugin,
    }];
    prepare_owned_typed_ir(
        parsed,
        &owners,
        options,
        behavior,
        sources,
        EntryLocalContext::default(),
    )
    .map(|(ir, facts, owned, _)| (ir, facts, owned))
}

struct TypedSourceOwner<'a> {
    source_id: u32,
    source_name: String,
    policy: FrontendPolicy,
    plugin: Option<&'a dyn super::SourcePlugin>,
}

// Select admission sites only. The shared IR remains authoritative for all
// inference, imported signatures, nominal bodies and validation queries.
fn owned_admission_sites(ir: &FrontendIr, owner: &TypedSourceOwner<'_>) -> FrontendIr {
    let mut owned = ir.clone();
    if owner.source_name.is_empty() {
        return owned;
    }
    let statements: Vec<_> = owned
        .stmts
        .into_iter()
        .zip(&ir.stmt_sources)
        .filter(|(_, source)| source.as_deref() == Some(owner.source_name.as_str()))
        .collect();
    owned.stmts = statements.iter().map(|(stmt, _)| stmt.clone()).collect();
    owned.stmt_sources = statements
        .into_iter()
        .map(|(_, source)| source.clone())
        .collect();
    owned
        .function_impls
        .retain(|index, _| ir.function_sources.get(index) == Some(&owner.source_name));
    owned
        .functions
        .retain(|decl| owned.function_impls.contains_key(&decl.index));
    owned
        .unknown_type_spans
        .retain(|span| span.source_id == owner.source_id);
    if let Some(index) = &ir.parsed_semantic_index {
        owned.local_bindings.retain(|(_, slot)| {
            index
                .local_decls
                .iter()
                .any(|decl| decl.slot == *slot && decl.ident_span.source_id == owner.source_id)
        });
        owned.struct_schemas.retain(|name, decl| {
            !decl.is_guest()
                || index.type_provenance.iter().any(|site| {
                    site.canonical_name == *name
                        && site.source_id == owner.source_id
                        && site.declaration_span.is_some()
                })
        });
    }
    owned
}

fn prepare_owned_typed_ir(
    mut parsed: FrontendIr,
    owners: &[TypedSourceOwner<'_>],
    options: &CompileSourceFileOptions,
    behavior: CompileBehavior,
    sources: &SourceMap,
    entry: EntryLocalContext<'_>,
) -> Result<
    (
        FrontendIr,
        typing::TypeInferenceResult,
        FrontendIr,
        Vec<CompileError>,
    ),
    SourceError,
> {
    for owner in owners
        .iter()
        .filter(|owner| owner.policy.typing_mode.is_strict())
    {
        let owned = owned_admission_sites(&parsed, owner);
        reject_strict_unknown_annotations(&owned).map_err(SourceError::Parse)?;
    }
    // Legalization and inference do not impose the root's language policy on
    // dependencies. Admission below uses each producer's own descriptor.
    // Omitted Option fields must be materialized before host admission.
    // Legalizing first turns a lawful `{}` into a host error, and the
    // host_error gate below would then skip this normalization entirely.
    super::option::normalize_omitted_option_fields(&mut parsed);
    let (mut legalized, host_error, rejections) =
        typing::legalize_for_admission(parsed, TypingMode::DynamicHints, entry.types);
    // Host-call resolutions and merged module formals exist only after
    // legalize. Fill Result schemas from those owners before ownership.
    // A failed host resolution keeps its own diagnostic.
    if host_error.is_none() {
        super::result::resolve_result_types(&mut legalized, entry.types)
            .map_err(SourceError::Compile)?;
        super::option::normalize_omitted_option_fields(&mut legalized);
        super::option::resolve_option_types(&mut legalized, entry.types)
            .map_err(SourceError::Compile)?;
    }
    super::try_anf::lower_partial_resource_args(&mut legalized).map_err(SourceError::Parse)?;
    parsed = legalized;
    let type_info = typing::infer_types(&parsed, TypingMode::DynamicHints, entry.types);
    let mut analysis_errors = Vec::new();
    let mut deferred_resolution_error = None;
    for owner in owners {
        let source_name = (!owner.source_name.is_empty()).then_some(owner.source_name.as_str());
        // Native analysis retains only positioned typing diagnostics from the
        // same linked/legalized IR. Plugin admission errors remain fatal;
        // recovery never admits unknown schemas, ownership or source hooks.
        if behavior.recover_host_errors && owner.plugin.is_none() {
            analysis_errors.extend(
                typing::analyze_source_type_consistency(
                    &parsed,
                    owner.policy.typing_mode,
                    entry.types,
                    source_name,
                    host_error.as_ref(),
                    &rejections,
                )
                .map_err(SourceError::Compile)?,
            );
        } else {
            typing::validate_source_type_consistency_with_host_error(
                &parsed,
                owner.policy.typing_mode,
                entry.types,
                source_name,
                host_error.as_ref(),
                &rejections,
            )
            .map_err(SourceError::Compile)?;
        }
        if owner.policy.typing_mode.is_strict()
            && let Err(error) = enforce_strict_type_resolution_with_host_recovery(
                &owned_admission_sites(&parsed, owner),
                &type_info,
                behavior.recover_host_errors && host_error.is_some(),
            )
        {
            // A failed catalog call can leave its result local Unknown. For
            // non-recovering entries retain the primary host diagnostic, but
            // still run independent ownership and source-hook admission.
            // Analysis must continue rejecting independent strict failures.
            if host_error.is_some() && !behavior.recover_host_errors {
                deferred_resolution_error.get_or_insert(error);
            } else {
                return Err(SourceError::Compile(error));
            }
        }
    }
    let logical_schemas = type_info.logical_schemas();
    parsed.semantic_index = Some(SemanticIndex::build(logical_schemas.clone(), &parsed));
    let logical_scope = rss_source_scope(owners);
    super::logical_boundary::lower_logical_print(
        &mut parsed,
        TypingMode::DynamicHints,
        entry.types,
        &logical_scope,
    )
    .map_err(SourceError::Compile)?;
    super::logical_boundary::lower_typed_json(&mut parsed, &logical_schemas, &logical_scope)
        .map_err(SourceError::Compile)?;
    typing::classify_map_stores(
        &mut parsed,
        TypingMode::DynamicHints,
        entry.types,
        rss_map_store_scope(owners),
    )
    .map_err(typing::map_admission_source_error)?;
    let owned_ir = enforce_owned_sources(
        parsed.clone(),
        &type_info,
        owners,
        behavior,
        sources,
        entry.availability,
        &rejections,
    )
    .map_err(SourceError::Parse)?;
    let mut owned_ir = owned_ir;
    let structs = owned_ir.struct_schemas.clone();
    super::try_anf::attach_err_cleanup_schemas(&mut owned_ir, &logical_schemas, &structs);
    for owner in owners {
        if let Some(plugin) = owner.plugin {
            let typed = FrontendTypedIr {
                source_id: Some(owner.source_id),
                ir: &parsed,
                local_schemas: &logical_schemas,
                host_api_catalog: options.host_api_catalog().map(Arc::as_ref),
                source_map: Some(sources),
            };
            plugin
                .validate_typed_ir(&typed)
                .map_err(SourceError::Compile)?;
        }
    }
    if let Some(error) = host_error {
        if !behavior.recover_host_errors {
            return Err(SourceError::Compile(error));
        }
        analysis_errors.push(error);
    }
    if let Some(error) = deferred_resolution_error {
        return Err(SourceError::Compile(error));
    }
    Ok((parsed, type_info, owned_ir, analysis_errors))
}

fn enforce_owned_sources(
    ir: FrontendIr,
    facts: &typing::TypeInferenceResult,
    owners: &[TypedSourceOwner<'_>],
    behavior: CompileBehavior,
    sources: &SourceMap,
    entry_locals: &[lifetime::EntryLocalAvailability],
    rejections: &[typing::CanonicalHostRejection],
) -> Result<FrontendIr, ParseError> {
    let owned_slots = facts
        .local_schemas
        .iter()
        .map(|schema| {
            schema
                .as_ref()
                .is_some_and(|schema| schema.contains_resource_with_named_types(&ir.struct_schemas))
        })
        .collect::<Vec<_>>();
    let policies = owners
        .iter()
        .map(|owner| (owner.source_name.clone(), owner.policy.ownership_checking))
        .collect();
    lifetime::enforce_source_availability_with_entry_locals(
        ir,
        entry_locals,
        behavior.clear_dead_locals,
        &owned_slots,
        &policies,
        owners
            .first()
            .is_some_and(|owner| owner.policy.ownership_checking),
        sources,
        rejections,
    )
}

fn collect_named_local_debug_ranges(parsed: &FrontendIr) -> HashMap<String, LocalDebugRange> {
    let slot_ranges = collect_local_debug_ranges(&parsed.stmts, &parsed.function_impls);
    let mut named_ranges = HashMap::<String, LocalDebugRange>::new();
    for (name, slot) in &parsed.local_bindings {
        let Some(range) = slot_ranges.get(slot).copied() else {
            continue;
        };
        let entry = named_ranges.entry(name.clone()).or_default();
        entry.declared_line = merge_min_debug_line(entry.declared_line, range.declared_line);
        entry.last_line = merge_max_debug_line(entry.last_line, range.last_line);
    }
    named_ranges
}

fn collect_local_debug_ranges(
    stmts: &[Stmt],
    function_impls: &HashMap<u16, FunctionImpl>,
) -> HashMap<LocalSlot, LocalDebugRange> {
    let mut ranges = HashMap::<LocalSlot, LocalDebugRange>::new();
    for stmt in stmts {
        record_stmt_local_debug_ranges(stmt, &mut ranges);
    }
    for function_impl in function_impls.values() {
        for stmt in &function_impl.body_stmts {
            record_stmt_local_debug_ranges(stmt, &mut ranges);
        }
        let fallback_line = function_impl
            .body_stmts
            .last()
            .map(stmt_source_line)
            .unwrap_or(1);
        let body_expr_line = if function_impl.body_expr_line > 0 {
            function_impl.body_expr_line
        } else {
            fallback_line
        };
        record_expr_local_debug_ranges(&function_impl.body_expr, body_expr_line, &mut ranges);
    }
    ranges
}

fn record_stmt_local_debug_ranges(stmt: &Stmt, ranges: &mut HashMap<LocalSlot, LocalDebugRange>) {
    match stmt {
        Stmt::Noop { .. } | Stmt::FuncDecl { .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {}
        Stmt::Drop { index, line } => {
            note_local_use(ranges, *index, *line);
        }
        Stmt::Let {
            index, expr, line, ..
        } => {
            note_local_decl(ranges, *index, *line);
            record_expr_local_debug_ranges(expr, *line, ranges);
        }
        Stmt::Assign {
            index, expr, line, ..
        } => {
            note_local_use(ranges, *index, *line);
            record_expr_local_debug_ranges(expr, *line, ranges);
        }
        Stmt::ClosureLet { line, closure, .. } => {
            for (source_slot, captured_slot) in &closure.capture_copies {
                note_local_use(ranges, *source_slot, *line);
                note_local_use(ranges, *captured_slot, *line);
            }
            record_expr_local_debug_ranges(&closure.body, *line, ranges);
        }
        Stmt::Expr { expr, line } => {
            record_expr_local_debug_ranges(expr, *line, ranges);
        }
        Stmt::IfElse {
            condition,
            then_branch,
            else_branch,
            line,
        } => {
            record_expr_local_debug_ranges(condition, *line, ranges);
            for nested in then_branch {
                record_stmt_local_debug_ranges(nested, ranges);
            }
            for nested in else_branch {
                record_stmt_local_debug_ranges(nested, ranges);
            }
        }
        Stmt::For {
            init,
            condition,
            post,
            body,
            line,
        } => {
            record_stmt_local_debug_ranges(init, ranges);
            record_expr_local_debug_ranges(condition, *line, ranges);
            record_stmt_local_debug_ranges(post, ranges);
            for nested in body {
                record_stmt_local_debug_ranges(nested, ranges);
            }
        }
        Stmt::While {
            condition,
            body,
            line,
        } => {
            record_expr_local_debug_ranges(condition, *line, ranges);
            for nested in body {
                record_stmt_local_debug_ranges(nested, ranges);
            }
        }
    }
}

fn record_expr_local_debug_ranges(
    expr: &Expr,
    line: u32,
    ranges: &mut HashMap<LocalSlot, LocalDebugRange>,
) {
    match expr {
        Expr::Null
        | Expr::Unit
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::Bytes(_)
        | Expr::String(_)
        | Expr::FunctionRef(..)
        | Expr::ModuleFunctionRef(..)
        | Expr::UnresolvedFunctionRef { .. } => {}
        Expr::Var(index) | Expr::MoveVar(index) => {
            note_local_use(ranges, *index, line);
        }
        Expr::MoveField { root, .. } | Expr::MoveIndex { root, .. } => {
            note_local_use(ranges, *root, line);
        }
        Expr::OptionalGet {
            field_projection: _,
            container,
            key,
            container_slot,
            key_slot,
            ..
        } => {
            note_local_use(ranges, *container_slot, line);
            note_local_use(ranges, *key_slot, line);
            record_expr_local_debug_ranges(container, line, ranges);
            record_expr_local_debug_ranges(key, line, ranges);
        }
        Expr::OptionUnwrapOr {
            value,
            value_slot,
            fallback,
            semantic_id: _,
        } => {
            note_local_use(ranges, *value_slot, line);
            record_expr_local_debug_ranges(value, line, ranges);
            record_expr_local_debug_ranges(fallback, line, ranges);
        }
        Expr::Call(_, _, args, _, _) | Expr::ModuleCall(_, _, args, _) => {
            for arg in args {
                record_expr_local_debug_ranges(arg, line, ranges);
            }
        }
        Expr::LocalCall(index, _, args, _) => {
            note_local_use(ranges, *index, line);
            for arg in args {
                record_expr_local_debug_ranges(arg, line, ranges);
            }
        }
        Expr::Closure(closure) => {
            for (source_slot, captured_slot) in &closure.capture_copies {
                note_local_use(ranges, *source_slot, line);
                note_local_use(ranges, *captured_slot, line);
            }
            record_expr_local_debug_ranges(&closure.body, line, ranges);
        }
        Expr::ClosureCall(closure, args) => {
            for arg in args {
                record_expr_local_debug_ranges(arg, line, ranges);
            }
            for (source_slot, captured_slot) in &closure.capture_copies {
                note_local_use(ranges, *source_slot, line);
                note_local_use(ranges, *captured_slot, line);
            }
            record_expr_local_debug_ranges(&closure.body, line, ranges);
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
            record_expr_local_debug_ranges(lhs, line, ranges);
            record_expr_local_debug_ranges(rhs, line, ranges);
        }
        Expr::Neg(inner)
        | Expr::Not(inner)
        | Expr::ToOwned(inner)
        | Expr::Borrow(inner)
        | Expr::BorrowMut(inner) => {
            record_expr_local_debug_ranges(inner, line, ranges);
        }
        Expr::IfElse {
            condition,
            then_expr,
            else_expr,
        } => {
            record_expr_local_debug_ranges(condition, line, ranges);
            record_expr_local_debug_ranges(then_expr, line, ranges);
            record_expr_local_debug_ranges(else_expr, line, ranges);
        }
        Expr::Match {
            value_slot,
            result_slot,
            value,
            arms,
            default,
        } => {
            note_local_use(ranges, *value_slot, line);
            note_local_use(ranges, *result_slot, line);
            record_expr_local_debug_ranges(value, line, ranges);
            for (pattern, arm_expr) in arms {
                if let Some(binding_slot) = pattern.binding_slot() {
                    note_local_use(ranges, binding_slot, line);
                }
                record_expr_local_debug_ranges(arm_expr, line, ranges);
            }
            record_expr_local_debug_ranges(default, line, ranges);
        }
        Expr::ResultMethod {
            receiver,
            argument,
            slots,
            ..
        } => {
            note_local_use(ranges, slots.receiver, line);
            note_local_use(ranges, slots.argument, line);
            note_local_use(ranges, slots.ok_binding, line);
            if let Some(slot) = slots.err_binding {
                note_local_use(ranges, slot, line);
            }
            record_expr_local_debug_ranges(receiver, line, ranges);
            record_expr_local_debug_ranges(argument, line, ranges);
        }
        Expr::OptionMethod {
            receiver,
            argument,
            slots,
            ..
        } => {
            note_local_use(ranges, slots.receiver, line);
            note_local_use(ranges, slots.argument, line);
            note_local_use(ranges, slots.some_binding, line);
            record_expr_local_debug_ranges(receiver, line, ranges);
            record_expr_local_debug_ranges(argument, line, ranges);
        }
        Expr::ResultConvert {
            value,
            value_slot,
            ok_binding,
            err_binding,
            ..
        } => {
            note_local_use(ranges, *value_slot, line);
            note_local_use(ranges, *ok_binding, line);
            note_local_use(ranges, *err_binding, line);
            record_expr_local_debug_ranges(value, line, ranges);
        }
        Expr::OptionConstruct { payload, .. } => {
            if let Some(payload) = payload {
                record_expr_local_debug_ranges(payload, line, ranges);
            }
        }
        Expr::OptionMatch {
            value,
            value_slot,
            some_binding,
            some_expr,
            none_expr,
            ..
        } => {
            note_local_use(ranges, *value_slot, line);
            if let Some(slot) = some_binding {
                note_local_use(ranges, *slot, line);
            }
            record_expr_local_debug_ranges(value, line, ranges);
            record_expr_local_debug_ranges(some_expr, line, ranges);
            record_expr_local_debug_ranges(none_expr, line, ranges);
        }
        other @ (Expr::ResultConstruct { .. }
        | Expr::ResultQuery { .. }
        | Expr::ResultMatch { .. }
        | Expr::ResultTry { .. }) => {
            other
                .visit_result_children(|child| record_expr_local_debug_ranges(child, line, ranges));
        }
        Expr::Block { stmts, expr } => {
            for stmt in stmts {
                record_stmt_local_debug_ranges(stmt, ranges);
            }
            record_expr_local_debug_ranges(expr, line, ranges);
        }
    }
}

fn note_local_decl(ranges: &mut HashMap<LocalSlot, LocalDebugRange>, slot: LocalSlot, line: u32) {
    let entry = ranges.entry(slot).or_default();
    entry.declared_line = Some(
        entry
            .declared_line
            .map_or(line, |current| current.min(line)),
    );
    entry.last_line = Some(entry.last_line.map_or(line, |current| current.max(line)));
}

fn note_local_use(ranges: &mut HashMap<LocalSlot, LocalDebugRange>, slot: LocalSlot, line: u32) {
    let entry = ranges.entry(slot).or_default();
    entry.last_line = Some(entry.last_line.map_or(line, |current| current.max(line)));
}

fn merge_min_debug_line(current: Option<u32>, incoming: Option<u32>) -> Option<u32> {
    match (current, incoming) {
        (Some(lhs), Some(rhs)) => Some(lhs.min(rhs)),
        (Some(lhs), None) => Some(lhs),
        (None, Some(rhs)) => Some(rhs),
        (None, None) => None,
    }
}

fn merge_max_debug_line(current: Option<u32>, incoming: Option<u32>) -> Option<u32> {
    match (current, incoming) {
        (Some(lhs), Some(rhs)) => Some(lhs.max(rhs)),
        (Some(lhs), None) => Some(lhs),
        (None, Some(rhs)) => Some(rhs),
        (None, None) => None,
    }
}

fn stmt_source_line(stmt: &Stmt) -> u32 {
    match stmt {
        Stmt::Noop { line }
        | Stmt::Let { line, .. }
        | Stmt::Assign { line, .. }
        | Stmt::ClosureLet { line, .. }
        | Stmt::FuncDecl { line, .. }
        | Stmt::Expr { line, .. }
        | Stmt::IfElse { line, .. }
        | Stmt::For { line, .. }
        | Stmt::While { line, .. }
        | Stmt::Break { line }
        | Stmt::Continue { line }
        | Stmt::Drop { line, .. } => *line,
    }
}

fn is_compiler_primitive_import(name: &str) -> bool {
    name.starts_with("__prim_")
}

fn rss_map_store_scope(owners: &[TypedSourceOwner<'_>]) -> typing::MapStoreScope {
    typing::MapStoreScope::Sources(
        owners
            .iter()
            .filter(|owner| owner.plugin.is_none())
            .map(|owner| owner.source_id)
            .collect::<HashSet<_>>(),
    )
}

/// Logical/JSON policy follows actual source provenance, never the root
/// frontend flavor. A single-producer IR without a source name keeps the
/// whole-IR scope it was compiled with.
fn rss_source_scope(owners: &[TypedSourceOwner<'_>]) -> super::logical_boundary::SourceScope {
    if owners.iter().any(|owner| owner.source_name.is_empty()) {
        return if owners.iter().all(|owner| owner.plugin.is_none()) {
            super::logical_boundary::SourceScope::all()
        } else {
            super::logical_boundary::SourceScope::none()
        };
    }
    super::logical_boundary::SourceScope::sources(
        owners
            .iter()
            .filter(|owner| owner.plugin.is_none())
            .map(|owner| (owner.source_name.clone(), owner.source_id))
            .collect(),
    )
}

fn frontend_policy_for_flavor(
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<FrontendPolicy, SourcePathError> {
    options
        .frontend_policy(flavor)
        .ok_or(SourcePathError::MissingFrontendPlugin(flavor))
}

#[cfg(all(test, feature = "runtime"))]
fn compile_parsed_output(
    source: String,
    parsed: FrontendIr,
    behavior: CompileBehavior,
    typing_mode: TypingMode,
    enable_local_move_semantics: bool,
) -> Result<CompiledProgram, SourceError> {
    compile_parsed_output_with_entry_locals(
        source,
        parsed,
        &[],
        &[],
        behavior,
        typing_mode,
        enable_local_move_semantics,
    )
}

#[cfg(all(test, feature = "runtime"))]
fn compile_parsed_output_with_entry_locals(
    source: String,
    parsed: FrontendIr,
    entry_locals: &[lifetime::EntryLocalAvailability],
    entry_local_types: &[typing::EntryLocalType],
    behavior: CompileBehavior,
    typing_mode: TypingMode,
    enable_local_move_semantics: bool,
) -> Result<CompiledProgram, SourceError> {
    compile_parsed_output_with_capture_output(
        source,
        parsed,
        entry_locals,
        entry_local_types,
        behavior,
        typing_mode,
        enable_local_move_semantics,
        None,
        None,
        typing::MapStoreScope::RustScript,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_parsed_output_with_capture_output(
    source: String,
    parsed: FrontendIr,
    entry_locals: &[lifetime::EntryLocalAvailability],
    entry_local_types: &[typing::EntryLocalType],
    behavior: CompileBehavior,
    typing_mode: TypingMode,
    enable_local_move_semantics: bool,
    certification: Option<&mut super::capture_certification::CaptureCertification>,
    capture_source_policies: Option<super::capture_certification::CaptureProducerPolicies<'_>>,
    map_store_scope: typing::MapStoreScope,
) -> Result<CompiledProgram, SourceError> {
    // Normal compilation passes no entry locals. The REPL uses this hook to treat
    // carried-over locals from prior entries as already available at snippet start.
    if typing_mode.is_strict() {
        reject_strict_unknown_annotations(&parsed).map_err(SourceError::Parse)?;
    }
    let local_debug_ranges = collect_named_local_debug_ranges(&parsed);
    let mut parsed = parsed;
    let logical_scope = super::logical_boundary::SourceScope::all();
    super::logical_boundary::lower_logical_print(
        &mut parsed,
        typing_mode,
        entry_local_types,
        &logical_scope,
    )
    .map_err(SourceError::Compile)?;
    super::result::resolve_result_types(&mut parsed, entry_local_types)
        .map_err(SourceError::Compile)?;
    super::option::normalize_omitted_option_fields(&mut parsed);
    super::option::resolve_option_types(&mut parsed, entry_local_types)
        .map_err(SourceError::Compile)?;
    let mut parsed =
        typing::legalize_builtins_and_bind_types(parsed, typing_mode, entry_local_types)
            .map_err(SourceError::Compile)?;
    super::try_anf::lower_partial_resource_args(&mut parsed).map_err(SourceError::Parse)?;
    typing::validate_if_else_type_consistency(&parsed, typing_mode, entry_local_types)
        .map_err(SourceError::Compile)?;
    let pre_lifetime_type_info = typing::infer_types(&parsed, typing_mode, entry_local_types);
    if typing_mode.is_strict() {
        enforce_strict_type_resolution(&parsed, &pre_lifetime_type_info)
            .map_err(SourceError::Compile)?;
    }
    super::logical_boundary::lower_logical_print(
        &mut parsed,
        typing_mode,
        entry_local_types,
        &logical_scope,
    )
    .map_err(SourceError::Compile)?;
    super::logical_boundary::lower_typed_json(
        &mut parsed,
        &pre_lifetime_type_info.local_schemas,
        &logical_scope,
    )
    .map_err(SourceError::Compile)?;
    typing::classify_map_stores(&mut parsed, typing_mode, entry_local_types, map_store_scope)
        .map_err(typing::map_admission_source_error)?;
    let owned_local_slots = pre_lifetime_type_info
        .local_schemas
        .iter()
        .map(|schema| {
            schema.as_ref().is_some_and(|schema| {
                schema.contains_resource_with_named_types(&parsed.struct_schemas)
            })
        })
        .collect::<Vec<_>>();
    let parsed = lifetime::enforce_local_availability_with_entry_locals(
        parsed,
        entry_locals,
        behavior.clear_dead_locals,
        enable_local_move_semantics,
        &owned_local_slots,
    )
    .map_err(SourceError::Parse)?;
    let mut parsed = parsed;
    let structs = parsed.struct_schemas.clone();
    super::try_anf::attach_err_cleanup_schemas(
        &mut parsed,
        &pre_lifetime_type_info.local_schemas,
        &structs,
    );
    compile_owned_ir_with_capture_output(
        source,
        parsed,
        entry_local_types,
        typing_mode,
        enable_local_move_semantics,
        local_debug_ranges,
        LocalLayoutPolicy::Compact,
        certification,
        capture_source_policies,
    )
    .map(|(compiled, _)| compiled)
}

/// Final layout belongs to the compilation owner, not current-snippet liveness.
/// REPL root bindings remain observable by later snippets, even on the first
/// compilation or when no persisted entry is referenced in this snippet.
#[derive(Clone, Copy)]
enum LocalLayoutPolicy<'a> {
    Compact,
    PersistentRoots(&'a [ReplLocalBinding]),
}

fn compile_owned_ir_with_root_projection(
    source: String,
    parsed: FrontendIr,
    entry_local_types: &[typing::EntryLocalType],
    typing_mode: TypingMode,
    enable_local_move_semantics: bool,
    local_debug_ranges: HashMap<String, LocalDebugRange>,
    local_layout: LocalLayoutPolicy<'_>,
) -> Result<(CompiledProgram, Vec<typing::EntryLocalType>), SourceError> {
    compile_owned_ir_with_capture_output(
        source,
        parsed,
        entry_local_types,
        typing_mode,
        enable_local_move_semantics,
        local_debug_ranges,
        local_layout,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_owned_ir_with_capture_output(
    source: String,
    parsed: FrontendIr,
    entry_local_types: &[typing::EntryLocalType],
    typing_mode: TypingMode,
    enable_local_move_semantics: bool,
    local_debug_ranges: HashMap<String, LocalDebugRange>,
    local_layout: LocalLayoutPolicy<'_>,
    certification: Option<&mut super::capture_certification::CaptureCertification>,
    capture_source_policies: Option<super::capture_certification::CaptureProducerPolicies<'_>>,
) -> Result<(CompiledProgram, Vec<typing::EntryLocalType>), SourceError> {
    // Authority follows each admitted producer, never the merged entry policy.
    let mut origins = certification.as_ref().map(|_| {
        let mut origins =
            typing::infer_types_with_capture_origins(&parsed, typing_mode, entry_local_types, &[])
                .2;
        let Some(policies) = capture_source_policies else {
            return Default::default();
        };
        origins.retain_admitted_producers(&parsed, policies);
        origins
    });
    // Classify named callable materialization on the final merged IR
    // (post-lifetime, so capture metadata and rewritten uses are
    // authoritative). Codegen consumes `requires_callable_slot` to omit
    // hidden callable slots for direct-only functions.
    //
    // The classification runs BEFORE local-slot compaction: it tracks
    // named-function values through slot flows, and merged physical slots
    // would collapse distinct flows into one slot, producing spurious
    // dynamic-target facts. Pre-compaction slots are the true frame-relative
    // value identities, so the classification is strictly more precise on
    // the unallocated IR.
    let callable_use_facts = materialization::classify_named_callables(&parsed);
    let assign_declarations = super::assign_declaration::capture(&parsed);
    let (parsed, entry_local_types, root_slots) = match local_layout {
        LocalLayoutPolicy::Compact if origins.is_none() => (
            lifetime::allocate_local_slots(parsed).map_err(SourceError::Parse)?,
            entry_local_types.to_vec(),
            Vec::new(),
        ),
        LocalLayoutPolicy::Compact => {
            let allocation = lifetime::allocate_local_slots_with_root_slots(parsed, &[])
                .map_err(SourceError::Parse)?;
            if let Some(origins) = &mut origins {
                origins.remap(&allocation.mapping);
            }
            (allocation.ir, entry_local_types.to_vec(), Vec::new())
        }
        LocalLayoutPolicy::PersistentRoots(bindings) => {
            // The parser/session owner identifies observable root bindings.
            // The frontend's cumulative locals count also contains callee
            // locals and must never be used as the persistent root set.
            let root_slots = bindings
                .iter()
                .map(|binding| {
                    parsed
                        .local_bindings
                        .iter()
                        .find(|(name, _)| name == &binding.name)
                        .map(|(_, slot)| *slot)
                        .ok_or_else(|| {
                            SourceError::Parse(ParseError::new(format!(
                                "missing persistent root binding '{}'",
                                binding.name
                            )))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let allocation = lifetime::allocate_local_slots_with_root_slots(parsed, &root_slots)
                .map_err(SourceError::Parse)?;
            if let Some(origins) = &mut origins {
                origins.remap(&allocation.mapping);
            }
            let remapped_types = entry_local_types
                .iter()
                .map(|entry| {
                    let slot = allocation
                        .mapping
                        .get(entry.slot as usize)
                        .copied()
                        .ok_or_else(|| {
                            SourceError::Parse(ParseError::new(
                                "entry local slot remap out of range",
                            ))
                        })?;
                    Ok(typing::EntryLocalType {
                        slot,
                        schema: entry.schema.clone(),
                        optional: entry.optional,
                    })
                })
                .collect::<Result<Vec<_>, SourceError>>()?;
            let root_slots = root_slots
                .iter()
                .map(|slot| allocation.mapping[*slot as usize])
                .collect();
            (allocation.ir, remapped_types, root_slots)
        }
    };
    let (type_info, root_projection) = typing::infer_types_with_root_projection(
        &parsed,
        typing_mode,
        &entry_local_types,
        &root_slots,
    );
    let FrontendIr {
        stmts,
        locals,
        local_bindings,
        struct_schemas,
        guest_type_declared_names,
        functions,
        function_impls,
        ..
    } = parsed;
    let function_decls = functions
        .iter()
        .cloned()
        .map(|decl| (decl.index, decl))
        .collect::<HashMap<_, _>>();

    // Milestone-5 observation for the crate's unit tests: capture the
    // classification keyed by the merged flat function identity before the
    // facts move into the Compiler, so tests observe exactly what the
    // compiler received. Compiled into unit-test builds only; never part of
    // the public API.
    #[cfg(test)]
    let mut callable_use_observations = functions
        .iter()
        .filter_map(|decl| {
            callable_use_facts.get(&decl.index).map(|facts| {
                materialization::CallableUseObservation {
                    function_index: decl.index,
                    name: decl.name.clone(),
                    facts: *facts,
                }
            })
        })
        .collect::<Vec<_>>();
    #[cfg(test)]
    callable_use_observations.sort_unstable_by_key(|observation| observation.function_index);

    let mut runtime_import_functions: Vec<FunctionDecl> = functions
        .iter()
        .filter(|func| !function_impls.contains_key(&func.index))
        .cloned()
        .collect();
    let mut call_index_remap = HashMap::<u16, u16>::new();
    for (next_index, func) in runtime_import_functions.iter_mut().enumerate() {
        let next_index = u16::try_from(next_index).map_err(|_| {
            SourceError::Parse(ParseError {
                span: None,
                code: None,
                line: 1,
                message: "too many host imports after RSS function inlining".to_string(),
            })
        })?;
        call_index_remap.insert(func.index, next_index);
        func.index = next_index;
    }
    let visible_runtime_import_functions = runtime_import_functions
        .iter()
        .filter(|func| !is_compiler_primitive_import(&func.name))
        .cloned()
        .collect::<Vec<_>>();
    let host_import_return_types = functions
        .iter()
        .filter(|func| !function_impls.contains_key(&func.index))
        .map(|func| (func.index, typing::BoundType::from(func.return_type)))
        .collect::<HashMap<_, _>>();
    let host_import_signatures = typing::build_host_import_signatures(&functions, &function_impls);

    let mut compiler = Compiler::new();
    compiler.set_assign_declarations(assign_declarations);
    compiler.set_type_inference(type_info);
    compiler.set_typing_mode(typing_mode);
    compiler.set_source(source);
    compiler.set_root_local_count(locals);
    compiler.set_function_decls(function_decls);
    compiler.set_function_impls(function_impls);
    compiler.set_callable_use_facts(callable_use_facts);
    compiler.set_struct_schemas(struct_schemas);
    compiler.set_guest_type_declared_names(guest_type_declared_names);
    compiler.set_host_import_return_types(host_import_return_types);
    compiler.set_host_import_signatures(host_import_signatures);
    compiler.set_call_index_remap(call_index_remap);
    compiler.set_host_imports(
        runtime_import_functions
            .iter()
            .map(|func| HostImport {
                name: func.name.clone(),
                arity: func.arity,
                return_type: func.return_type,
            })
            .collect(),
    );
    compiler.set_enable_local_move_semantics(enable_local_move_semantics);
    for func in &functions {
        compiler.add_function_debug(func);
    }
    for (name, index) in local_bindings {
        let range = local_debug_ranges.get(&name).copied().unwrap_or_default();
        compiler
            .add_local_debug(name, index, range.declared_line, range.last_line)
            .map_err(SourceError::Compile)?;
    }
    let mut program = match (certification, origins) {
        (Some(output), Some(origins)) => {
            compiler.compile_program_certified(&stmts, &origins, output)
        }
        _ => compiler.compile_program(&stmts),
    }
    .map_err(SourceError::Compile)?;
    program.local_count = program.local_count.max(locals);
    let runtime_locals = program.local_count;
    Ok((
        CompiledProgram {
            program,
            locals: runtime_locals,
            functions: visible_runtime_import_functions,
            #[cfg(test)]
            callable_use_facts: callable_use_observations,
        },
        root_projection,
    ))
}

#[derive(Clone, Debug)]
struct StrictSlotSite {
    name: String,
    kind: &'static str,
    line: Option<u32>,
    source_name: Option<String>,
}

fn reject_strict_unknown_annotations(parsed: &FrontendIr) -> Result<(), ParseError> {
    let Some(span) = parsed.unknown_type_spans.first().copied() else {
        return Ok(());
    };
    Err(ParseError {
        line: 1,
        message:
            "strict frontends require concrete compile-time types; 'unknown' annotations are not allowed"
                .to_string(),
        span: Some(span),
        code: Some("E_STRICT_UNKNOWN_TYPE".to_string()),
    })
}

fn enforce_strict_type_resolution(
    parsed: &FrontendIr,
    type_info: &typing::TypeInferenceResult,
) -> Result<(), CompileError> {
    enforce_strict_type_resolution_with_host_recovery(parsed, type_info, false)
}

fn enforce_strict_type_resolution_with_host_recovery(
    parsed: &FrontendIr,
    type_info: &typing::TypeInferenceResult,
    recover_host_results: bool,
) -> Result<(), CompileError> {
    let parsed_index = parsed.parsed_semantic_index.as_ref();
    for schema in parsed.struct_schemas.values() {
        if schema_is_fully_known(&schema.body_schema) {
            continue;
        }
        let span = parsed_index.and_then(|index| {
            index
                .struct_decls
                .iter()
                .find(|site| {
                    site.name == schema.name
                        || index.type_provenance.iter().any(|provenance| {
                            provenance.canonical_name == schema.name
                                && provenance.declaration_span == Some(site.ident_span)
                        })
                })
                .map(|site| site.ident_span)
        });
        return Err(CompileError::StrictTypingRequired {
            line: None,
            source_name: None,
            detail: format!(
                "struct '{}' contains non-concrete field types; strict typing requires concrete schemas",
                schema.name
            ),
            span,
        });
    }

    let function_decl_lines = collect_function_decl_lines(&parsed.stmts);
    for decl in &parsed.functions {
        if let Some(schema) = decl.return_schema.as_ref()
            && !schema_is_fully_known(schema)
        {
            let span = parsed_index.and_then(|index| {
                index
                    .func_decls
                    .iter()
                    .find(|site| site.function_index == decl.index)
                    .map(|site| site.ident_span)
            });
            return Err(CompileError::StrictTypingRequired {
                line: function_decl_lines.get(&decl.index).copied(),
                source_name: parsed.function_sources.get(&decl.index).cloned(),
                detail: format!(
                    "function '{}' uses a non-concrete return schema; strict typing requires concrete return types",
                    decl.name
                ),
                span,
            });
        }
    }

    for (slot, site) in collect_strict_slot_sites(parsed) {
        if slot_is_fully_typed(slot, type_info) {
            continue;
        }
        // Only a direct unresolved catalog-call result is diagnostic fallout.
        // Keep its schema Unknown and all owner hooks/ownership checks intact;
        // unrelated locals and parameters still require strict admission.
        if recover_host_results
            && site.kind == "local"
            && (has_unresolved_host_initializer(&parsed.stmts, slot, parsed)
                || parsed.function_impls.values().any(|implementation| {
                    has_unresolved_host_initializer(&implementation.body_stmts, slot, parsed)
                }))
        {
            continue;
        }
        let span = parsed_index.and_then(|index| {
            index
                .local_decls
                .iter()
                .find(|decl| decl.slot == slot)
                .map(|decl| decl.ident_span)
                .or_else(|| {
                    index
                        .local_refs
                        .iter()
                        .find(|reference| reference.slot == slot)
                        .map(|reference| reference.ident_span)
                })
        });
        return Err(CompileError::StrictTypingRequired {
            line: site.line,
            source_name: site.source_name,
            detail: format!(
                "{} '{}' does not resolve to a concrete compile-time type under strict typing",
                site.kind, site.name
            ),
            span,
        });
    }

    Ok(())
}

fn has_unresolved_host_initializer(stmts: &[Stmt], slot: LocalSlot, ir: &FrontendIr) -> bool {
    stmts.iter().any(|stmt| match stmt {
        Stmt::Let {
            index,
            expr: Expr::Call(function, _, _, None, _),
            declared_schema: None,
            ..
        } if *index == slot => ir
            .host_api_metadata
            .as_ref()
            .and_then(|metadata| metadata.candidates(*function))
            .is_some(),
        Stmt::IfElse {
            then_branch,
            else_branch,
            ..
        } => {
            has_unresolved_host_initializer(then_branch, slot, ir)
                || has_unresolved_host_initializer(else_branch, slot, ir)
        }
        Stmt::For {
            init, post, body, ..
        } => {
            has_unresolved_host_initializer(std::slice::from_ref(init.as_ref()), slot, ir)
                || has_unresolved_host_initializer(std::slice::from_ref(post.as_ref()), slot, ir)
                || has_unresolved_host_initializer(body, slot, ir)
        }
        Stmt::While { body, .. } => has_unresolved_host_initializer(body, slot, ir),
        _ => false,
    })
}

fn slot_is_fully_typed(slot: LocalSlot, type_info: &typing::TypeInferenceResult) -> bool {
    let slot_index = usize::from(slot);
    if type_info
        .callable_slots
        .get(slot_index)
        .copied()
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(schema) = type_info
        .local_schemas
        .get(slot_index)
        .and_then(|schema| schema.as_ref())
    {
        return schema_is_fully_known(schema);
    }
    type_info.local_types.get(slot_index).copied() != Some(crate::ValueType::Unknown)
}

fn schema_is_fully_known(schema: &TypeSchema) -> bool {
    match schema {
        TypeSchema::Unknown => false,
        TypeSchema::Null
        | TypeSchema::Unit
        | TypeSchema::Int
        | TypeSchema::Float
        | TypeSchema::Number
        | TypeSchema::Bool
        | TypeSchema::String
        | TypeSchema::Bytes
        | TypeSchema::GenericParam(_) => true,
        // A resource is fully known: its key fixes the nominal type statically.
        TypeSchema::Resource(_) => true,
        TypeSchema::Optional(inner) => {
            // Optional unknown is the host-catalog stand-in for an unavailable
            // union (HTTP request body is string or bytes). Map/array already
            // treat unknown payloads as fully known.
            matches!(inner.as_ref(), TypeSchema::Unknown) || schema_is_fully_known(inner)
        }
        // A logical Option must have a resolved payload schema; `Unknown`
        // inside is exactly the missing type argument this pass rejects.
        TypeSchema::Option(inner) => schema_is_fully_known(inner),
        TypeSchema::Named(_, type_args) => type_args.iter().all(schema_is_fully_known),
        TypeSchema::Array(item) | TypeSchema::Map(item) => {
            matches!(item.as_ref(), TypeSchema::Unknown) || schema_is_fully_known(item)
        }
        TypeSchema::ArrayTuple(items) => items.iter().all(schema_is_fully_known),
        TypeSchema::ArrayTupleRest { prefix, rest } => {
            prefix.iter().all(schema_is_fully_known) && schema_is_fully_known(rest)
        }
        TypeSchema::Object(fields) => fields.values().all(schema_is_fully_known),
        TypeSchema::Callable { params, result } => {
            params.iter().all(schema_is_fully_known) && schema_is_fully_known(result)
        }
        TypeSchema::Result { ok, err } => schema_is_fully_known(ok) && schema_is_fully_known(err),
    }
}

fn collect_strict_slot_sites(parsed: &FrontendIr) -> Vec<(LocalSlot, StrictSlotSite)> {
    let mut sites = Vec::new();
    let local_debug_ranges = collect_local_debug_ranges(&parsed.stmts, &parsed.function_impls);
    let local_source_names = collect_local_source_names(parsed);
    for (name, slot) in &parsed.local_bindings {
        let line = local_debug_ranges
            .get(slot)
            .and_then(|range| range.declared_line);
        sites.push((
            *slot,
            StrictSlotSite {
                name: name.clone(),
                kind: "local",
                line,
                source_name: local_source_names.get(slot).cloned().flatten(),
            },
        ));
    }

    let function_decl_lines = collect_function_decl_lines(&parsed.stmts);
    for decl in &parsed.functions {
        let Some(function_impl) = parsed.function_impls.get(&decl.index) else {
            continue;
        };
        for (name, slot) in decl.args.iter().zip(function_impl.param_slots.iter()) {
            sites.push((
                *slot,
                StrictSlotSite {
                    name: name.clone(),
                    kind: "parameter",
                    line: function_decl_lines.get(&decl.index).copied(),
                    source_name: parsed.function_sources.get(&decl.index).cloned(),
                },
            ));
        }
    }

    sites.sort_by_key(|(slot, _)| *slot);
    sites
}

fn collect_local_source_names(parsed: &FrontendIr) -> HashMap<LocalSlot, Option<String>> {
    let mut out = HashMap::new();
    for (index, stmt) in parsed.stmts.iter().enumerate() {
        let source_name = parsed
            .stmt_sources
            .get(index)
            .and_then(|source| source.as_deref());
        record_local_source_names(std::slice::from_ref(stmt), source_name, &mut out);
    }
    for decl in &parsed.functions {
        let Some(function_impl) = parsed.function_impls.get(&decl.index) else {
            continue;
        };
        let source_name = parsed.function_sources.get(&decl.index).map(String::as_str);
        record_local_source_names(&function_impl.body_stmts, source_name, &mut out);
    }
    out
}

fn record_local_source_names(
    stmts: &[Stmt],
    source_name: Option<&str>,
    out: &mut HashMap<LocalSlot, Option<String>>,
) {
    let source_name = source_name.map(str::to_string);
    for stmt in stmts {
        match stmt {
            Stmt::Let { index, .. } => {
                out.entry(*index).or_insert_with(|| source_name.clone());
            }
            Stmt::IfElse {
                then_branch,
                else_branch,
                ..
            } => {
                record_local_source_names(then_branch, source_name.as_deref(), out);
                record_local_source_names(else_branch, source_name.as_deref(), out);
            }
            Stmt::For {
                init, post, body, ..
            } => {
                record_local_source_names(
                    std::slice::from_ref(init.as_ref()),
                    source_name.as_deref(),
                    out,
                );
                record_local_source_names(
                    std::slice::from_ref(post.as_ref()),
                    source_name.as_deref(),
                    out,
                );
                record_local_source_names(body, source_name.as_deref(), out);
            }
            Stmt::While { body, .. } => {
                record_local_source_names(body, source_name.as_deref(), out);
            }
            Stmt::Noop { .. }
            | Stmt::Assign { .. }
            | Stmt::ClosureLet { .. }
            | Stmt::FuncDecl { .. }
            | Stmt::Expr { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. }
            | Stmt::Drop { .. } => {}
        }
    }
}

/// Retains compiler capture authority while preserving ordinary source admission.
pub fn compile_source_with_capture_certification(
    source: &str,
) -> Result<super::CertifiedCompilation, SourceError> {
    let source = source.to_owned();
    run_with_compiler_stack(move || {
        let mut facts = Default::default();
        let compiled = compile_source_with_flavor_capture_output(
            &source,
            SourceFlavor::RustScript,
            CompileBehavior::DEFAULT,
            Some(&mut facts),
        )?;
        Ok(super::CertifiedCompilation { compiled, facts })
    })
}

pub fn compile_source(source: &str) -> Result<CompiledProgram, SourceError> {
    compile_source_with_flavor(source, SourceFlavor::RustScript)
}

/// Analyze a source string without generating bytecode, returning a
/// [`SemanticModel`] for language-service queries.
///
/// This is the primary entry point for editor tooling: it parses, legalizes,
/// type-checks, and builds the semantic index, but does NOT produce bytecode
/// or run the VM. The returned [`SemanticModel`] can be used for hover,
/// signature help, completions, go-to-definition, and diagnostics.
///
/// Errors are returned as [`SourceError`] when the source cannot be parsed
/// or compiled. The caller can still inspect the model's diagnostics for
/// recoverable errors (typing, host resolution).
pub fn analyze_source(source: &str) -> Result<SemanticModel, SourceError> {
    analyze_source_with_flavor(source, SourceFlavor::RustScript)
}

/// Analyze a source string with a specific flavor, without generating
/// bytecode. See [`analyze_source`] for details.
pub fn analyze_source_with_flavor(
    source: &str,
    flavor: SourceFlavor,
) -> Result<SemanticModel, SourceError> {
    let effective = default_standard_catalog_options(flavor, &CompileSourceFileOptions::default());
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source("<source>", source.to_string());
    let parsed = frontends::parse_source(source, flavor, &effective).map_err(|err| {
        SourceError::Parse(err.with_line_span_from_source(&source_map, source_id))
    })?;
    let policy = frontend_policy_for_flavor(flavor, &effective)
        .map_err(|err| SourceError::Parse(ParseError::new(err.to_string())))?;
    analyze_parsed_output(
        source.to_string(),
        parsed,
        source_map,
        policy,
        effective.host_api_catalog().cloned(),
        None,
    )
}

/// Analyze a source file path without generating bytecode, returning a
/// [`SemanticModel`] for language-service queries.
///
/// See [`analyze_source`] for details. This variant reads the source from
/// a file path and supports module resolution and custom catalogs.
pub fn analyze_source_file(path: impl AsRef<Path>) -> Result<SemanticModel, SourcePathError> {
    analyze_source_file_with_options(path, CompileSourceFileOptions::default())
}

/// Analyze a source file with custom options (catalog, module overrides, etc.)
/// without generating bytecode. See [`analyze_source`] for details.
pub fn analyze_source_file_with_options(
    path: impl AsRef<Path>,
    options: CompileSourceFileOptions,
) -> Result<SemanticModel, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    run_with_compiler_stack(move || analyze_source_file_impl(&path, &options))
}

/// Analyze a source file whose entry text is provided explicitly (in-memory,
/// e.g. the current editor buffer) instead of being read from disk, without
/// generating bytecode.
///
/// This is the language-server analysis entry: the caller supplies the entry
/// file's *current* text (which overrides anything on disk), while imported
/// modules resolve from disk or via `CompileSourceFileOptions` module
/// overrides. The returned [`SemanticModel`] is identical to what
/// [`analyze_source_file_with_options`] produces for the same effective text.
///
/// The flavor is derived from the path (`.rss` -> RustScript, etc.) exactly
/// as in [`analyze_source_file_with_options`].
pub fn analyze_source_from_string_with_options(
    path: impl AsRef<Path>,
    source: &str,
    options: CompileSourceFileOptions,
) -> Result<SemanticModel, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        let options_ref = options;
        analyze_source_string_at_path(
            &path,
            flavor_for_path(&path, &options_ref)?,
            &source_owned,
            &options_ref,
        )
    })
}

/// Derive the source flavor for a path, honoring the options' source plugins.
fn flavor_for_path(
    path: &Path,
    options: &CompileSourceFileOptions,
) -> Result<SourceFlavor, SourcePathError> {
    SourceFlavor::from_path_with_options(path, options)
}

fn analyze_source_file_impl(
    path: &Path,
    options: &CompileSourceFileOptions,
) -> Result<SemanticModel, SourcePathError> {
    let flavor = SourceFlavor::from_path_with_options(path, options)?;
    let source_raw = std::fs::read_to_string(path)?;
    analyze_source_string_at_path(path, flavor, &source_raw, options)
}

fn analyze_source_string_at_path(
    path: &Path,
    flavor: SourceFlavor,
    source: &str,
    options: &CompileSourceFileOptions,
) -> Result<SemanticModel, SourcePathError> {
    let effective = default_standard_catalog_options(flavor, options);
    let policy = frontend_policy_for_flavor(flavor, &effective)?;
    let loaded = load_units_for_source_file(path, flavor, source, &effective)?;
    analyze_loaded_units(
        loaded.units,
        policy,
        loaded.sources,
        Some(loaded.module_graph),
        flavor,
        &effective,
    )
}

/// Analyze the merged output of the module loader through the shared
/// frontend pipeline: merge units, then legalize + type-check + build the
/// provenance-driven semantic index. No second parser is involved.
fn analyze_loaded_units(
    units: Vec<ParsedUnit>,
    policy: FrontendPolicy,
    sources: SourceMap,
    module_graph: Option<ModuleGraph>,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<SemanticModel, SourcePathError> {
    // Diagnostic recovery uses the same finalized owner admission as compile
    // and hints. A host error grants no execution authority.
    let mut prepared = prepare_typed_units(
        units,
        sources,
        policy,
        flavor,
        options,
        CompileBehavior::ANALYZE,
        None,
    )?;
    let errors = std::mem::take(&mut prepared.analysis_errors);
    prepared.module_graph = module_graph;
    Ok(match prepared.module_graph {
        Some(module_graph) => SemanticModel::new_with_module_graph(
            prepared.ir,
            prepared.sources,
            prepared.catalog,
            errors,
            module_graph,
        ),
        None => SemanticModel::new(prepared.ir, prepared.sources, prepared.catalog, errors),
    })
}

fn analyze_parsed_output(
    _source: String,
    parsed: FrontendIr,
    source_map: SourceMap,
    policy: FrontendPolicy,
    custom_catalog: Option<Arc<HostApiCatalog>>,
    module_graph: Option<ModuleGraph>,
) -> Result<SemanticModel, SourceError> {
    let catalog = custom_catalog.unwrap_or_else(default_analyze_catalog);
    let options = CompileSourceFileOptions::new().with_host_api_catalog(Arc::clone(&catalog));
    let owners = [TypedSourceOwner {
        source_id: 0,
        source_name: String::new(),
        policy,
        plugin: None,
    }];
    let (ir, _, _, errors) = prepare_owned_typed_ir(
        parsed,
        &owners,
        &options,
        CompileBehavior::ANALYZE,
        &source_map,
        EntryLocalContext::default(),
    )?;

    Ok(match module_graph {
        Some(module_graph) => {
            SemanticModel::new_with_module_graph(ir, source_map, catalog, errors, module_graph)
        }
        None => SemanticModel::new(ir, source_map, catalog, errors),
    })
}

pub fn lint_trailing_function_return_semicolons(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<ParseError>, ParseError> {
    let Some(dialect) =
        frontends::parser_dialect_for_flavor(flavor, &CompileSourceFileOptions::default())
    else {
        return Ok(Vec::new());
    };
    parser::lint_trailing_function_return_semicolons(source, 0, dialect)
}

pub fn lint_unknown_type_annotations(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<crate::compiler::source_map::Span>, SourceError> {
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source("<source>", source.to_string());
    let parsed = frontends::parse_source(source, flavor, &CompileSourceFileOptions::default())
        .map_err(|err| {
            SourceError::Parse(err.with_line_span_from_source(&source_map, source_id))
        })?;
    Ok(parsed.unknown_type_spans)
}

pub fn lint_unknown_inferred_local_types(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<UnknownInferredLocal>, SourceError> {
    lint_unknown_inferred_local_types_impl(source, flavor)
}

pub fn collect_inferred_local_type_hints(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<InferredLocalTypeHint>, SourceError> {
    collect_inferred_local_type_hints_impl(source, flavor)
}

pub fn collect_inferred_local_type_hints_with_options(
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<Vec<InferredLocalTypeHint>, SourcePathError> {
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        collect_inferred_local_type_hints_with_options_impl(&source_owned, flavor, &options)
    })
}

pub fn collect_inferred_local_type_hints_at_path_with_options(
    path: impl AsRef<Path>,
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<Vec<InferredLocalTypeHint>, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        collect_inferred_local_type_hints_at_path_with_options_impl(
            &path,
            &source_owned,
            flavor,
            &options,
        )
    })
}

pub fn lint_unknown_inferred_local_types_with_options(
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<Vec<UnknownInferredLocal>, SourcePathError> {
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        lint_unknown_inferred_local_types_with_options_impl(&source_owned, flavor, &options)
    })
}

pub fn lint_unknown_inferred_local_types_at_path_with_options(
    path: impl AsRef<Path>,
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<Vec<UnknownInferredLocal>, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        lint_unknown_inferred_local_types_at_path_with_options_impl(
            &path,
            &source_owned,
            flavor,
            &options,
        )
    })
}

fn lint_unknown_inferred_local_types_impl(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<UnknownInferredLocal>, SourceError> {
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source("<source>", source.to_string());
    let parsed = frontends::parse_source(source, flavor, &CompileSourceFileOptions::default())
        .map_err(|err| {
            SourceError::Parse(err.with_line_span_from_source(&source_map, source_id))
        })?;
    collect_unknown_inferred_local_types(&source_map, source_id, parsed)
        .map_err(SourceError::Compile)
}

fn collect_inferred_local_type_hints_impl(
    source: &str,
    flavor: SourceFlavor,
) -> Result<Vec<InferredLocalTypeHint>, SourceError> {
    let options = CompileSourceFileOptions::default();
    let policy = frontend_policy_for_flavor(flavor, &options)
        .map_err(|error| SourceError::Parse(ParseError::new(error.to_string())))?;
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source("<source>", source.to_string());
    let parsed = frontends::parse_source(source, flavor, &options).map_err(|err| {
        SourceError::Parse(err.with_line_span_from_source(&source_map, source_id))
    })?;
    let (ir, type_info, _) = prepare_typed_ir(
        parsed,
        policy,
        &options,
        CompileBehavior::DEFAULT,
        None,
        &source_map,
    )?;
    Ok(collect_named_local_type_hints(&ir, &type_info, &source_map))
}

fn lint_unknown_inferred_local_types_with_options_impl(
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<Vec<UnknownInferredLocal>, SourcePathError> {
    if !options.has_module_overrides()
        && !options.has_source_plugins()
        && options.host_api_catalog().is_none()
    {
        return lint_unknown_inferred_local_types_impl(source, flavor)
            .map_err(SourcePathError::Source);
    }

    let path = virtual_inmemory_entry_path(flavor, options)?;
    lint_unknown_inferred_local_types_at_path_with_options_impl(&path, source, flavor, options)
}

fn collect_inferred_local_type_hints_with_options_impl(
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<Vec<InferredLocalTypeHint>, SourcePathError> {
    let path = virtual_inmemory_entry_path(flavor, options)?;
    collect_inferred_local_type_hints_at_path_with_options_impl(&path, source, flavor, options)
}

fn lint_unknown_inferred_local_types_at_path_with_options_impl(
    path: &Path,
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<Vec<UnknownInferredLocal>, SourcePathError> {
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source(path.display().to_string(), source.to_string());
    let loaded = load_units_for_source_file(path, flavor, source, options)?;
    let parsed = loaded
        .units
        .into_iter()
        .last()
        .map(|unit| unit.parsed)
        .expect("root parsed unit should always be present");
    collect_unknown_inferred_local_types(&source_map, source_id, parsed)
        .map_err(|error| SourcePathError::Source(SourceError::Compile(error)))
}

fn collect_inferred_local_type_hints_at_path_with_options_impl(
    path: &Path,
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<Vec<InferredLocalTypeHint>, SourcePathError> {
    let policy = frontend_policy_for_flavor(flavor, options)?;
    let loaded = load_units_for_source_file(path, flavor, source, options)?;
    let prepared = prepare_typed_units(
        loaded.units,
        loaded.sources,
        policy,
        flavor,
        options,
        CompileBehavior::DEFAULT,
        Some(loaded.module_graph),
    )?;
    Ok(collect_named_local_type_hints(
        &prepared.ir,
        &prepared.type_info,
        &prepared.sources,
    ))
}

fn collect_unknown_inferred_local_types(
    source_map: &SourceMap,
    source_id: u32,
    parsed: FrontendIr,
) -> Result<Vec<UnknownInferredLocal>, CompileError> {
    let local_debug_ranges = collect_local_debug_ranges(&parsed.stmts, &parsed.function_impls);
    let parsed = typing::legalize_builtins_and_bind_types(parsed, TypingMode::DynamicHints, &[])?;
    let type_info = typing::infer_types(&parsed, TypingMode::DynamicHints, &[]);

    let mut warnings = Vec::new();
    for (name, slot) in &parsed.local_bindings {
        let Some(range) = local_debug_ranges.get(slot) else {
            continue;
        };
        let Some(line_u32) = range.declared_line else {
            continue;
        };
        let slot_index = usize::from(*slot);
        if type_info
            .callable_slots
            .get(slot_index)
            .copied()
            .unwrap_or(false)
        {
            continue;
        }
        if type_info
            .local_schema_labels
            .get(slot_index)
            .and_then(|label| label.as_ref())
            .is_some_and(|label| label != "unknown")
        {
            continue;
        }
        if type_info.local_types.get(slot_index) != Some(&crate::ValueType::Unknown) {
            continue;
        }
        let line = usize::try_from(line_u32).unwrap_or(usize::MAX);
        warnings.push(UnknownInferredLocal {
            name: name.clone(),
            line,
            span: find_local_name_span(source_map, source_id, line, name)
                .or_else(|| source_map.line_span(source_id, line)),
        });
    }
    Ok(warnings)
}

fn collect_named_local_type_hints(
    parsed: &FrontendIr,
    type_info: &typing::TypeInferenceResult,
    source_map: &SourceMap,
) -> Vec<InferredLocalTypeHint> {
    let logical_schemas = type_info.logical_schemas();
    let slot_ranges = collect_local_debug_ranges(&parsed.stmts, &parsed.function_impls);
    let semantic_index = parsed.semantic_index.as_ref();
    let mut seen = std::collections::HashSet::new();
    let mut hints = Vec::new();

    if let Some(semantic_index) = semantic_index {
        // Linked IR is merged in dependency order; editor hints follow source
        // provenance instead, retaining every declaration from every owner.
        let mut declarations = semantic_index.parsed.local_decls.iter().collect::<Vec<_>>();
        declarations.sort_by_key(|decl| {
            (
                decl.ident_span.source_id,
                decl.ident_span.lo,
                decl.ident_span.hi,
            )
        });
        for decl in declarations {
            let declaration_identity = (
                decl.ident_span.source_id,
                decl.slot,
                decl.ident_span.lo,
                decl.ident_span.hi,
            );
            if !seen.insert(declaration_identity) {
                continue;
            }
            let schema = logical_schemas
                .get(usize::from(decl.slot))
                .cloned()
                .flatten();
            let declaration_line = source_map
                .line_col_for_offset(decl.ident_span.source_id, decl.ident_span.lo)
                .and_then(|(line, _)| u32::try_from(line).ok());
            let range = slot_ranges.get(&decl.slot);
            hints.push(InferredLocalTypeHint {
                source_name: source_map
                    .file_name(decl.ident_span.source_id)
                    .map(str::to_string),
                name: decl.name.clone(),
                inferred_type: schema
                    .as_ref()
                    .map(|schema| {
                        typing::render_schema_label(
                            &parsed.source_schema(schema, decl.ident_span.source_id),
                        )
                    })
                    .unwrap_or_else(|| inferred_slot_type_name(type_info, decl.slot)),
                declared_line: declaration_line
                    .or_else(|| range.and_then(|range| range.declared_line)),
                last_line: range.and_then(|range| range.last_line),
                schema,
                span: source_map
                    .span_text(decl.ident_span)
                    .map(|_| decl.ident_span),
            });
        }

        for function in &parsed.functions {
            let Some(function_impl) = parsed.function_impls.get(&function.index) else {
                continue;
            };
            let Some(function_site) = semantic_index
                .parsed
                .func_decls
                .iter()
                .find(|site| site.function_index == function.index)
            else {
                continue;
            };
            let declared_line = source_map
                .line_col_for_offset(
                    function_site.ident_span.source_id,
                    function_site.ident_span.lo,
                )
                .and_then(|(line, _)| u32::try_from(line).ok());
            let last_line = function_scope_last_line(function_impl).or(declared_line);
            for (name, slot) in function.args.iter().zip(function_impl.param_slots.iter()) {
                let parameter_has_site = semantic_index.parsed.local_decls.iter().any(|decl| {
                    decl.ident_span.source_id == function_site.ident_span.source_id
                        && decl.slot == *slot
                        && decl.name == *name
                        && (decl.decl_order as usize) < function.args.len()
                });
                if parameter_has_site {
                    continue;
                }
                if !seen.insert((
                    function_site.ident_span.source_id,
                    *slot,
                    usize::MAX,
                    usize::MAX,
                )) {
                    continue;
                }
                let schema = logical_schemas.get(usize::from(*slot)).cloned().flatten();
                let range = slot_ranges.get(slot);
                hints.push(InferredLocalTypeHint {
                    source_name: source_map
                        .file_name(function_site.ident_span.source_id)
                        .map(str::to_string),
                    name: name.clone(),
                    inferred_type: schema
                        .as_ref()
                        .map(typing::render_schema_label)
                        .unwrap_or_else(|| inferred_slot_type_name(type_info, *slot)),
                    declared_line: range
                        .and_then(|range| range.declared_line)
                        .or(declared_line),
                    last_line: range.and_then(|range| range.last_line).or(last_line),
                    schema,
                    span: None,
                });
            }
        }
    } else {
        for (name, slot) in &parsed.local_bindings {
            let schema = logical_schemas.get(usize::from(*slot)).cloned().flatten();
            let range = slot_ranges.get(slot);
            hints.push(InferredLocalTypeHint {
                source_name: None,
                name: name.clone(),
                inferred_type: schema
                    .as_ref()
                    .map(typing::render_schema_label)
                    .unwrap_or_else(|| inferred_slot_type_name(type_info, *slot)),
                declared_line: range.and_then(|range| range.declared_line),
                last_line: range.and_then(|range| range.last_line),
                schema,
                span: None,
            });
        }
    }
    hints
}

fn inferred_slot_type_name(type_info: &typing::TypeInferenceResult, slot: LocalSlot) -> String {
    let slot_index = usize::from(slot);
    if type_info
        .callable_slots
        .get(slot_index)
        .copied()
        .unwrap_or(false)
    {
        return "function".to_string();
    }
    if let Some(label) = type_info
        .local_schema_labels
        .get(slot_index)
        .and_then(|label| label.as_ref())
        .filter(|label| label.as_str() != "unknown")
    {
        return label.clone();
    }
    value_type_name(
        type_info
            .local_types
            .get(slot_index)
            .copied()
            .unwrap_or(crate::ValueType::Unknown),
    )
    .to_string()
}

fn value_type_name(value: crate::ValueType) -> &'static str {
    match value {
        crate::ValueType::Unknown => "unknown",
        crate::ValueType::Null => "null",
        crate::ValueType::Int => "int",
        crate::ValueType::Float => "float",
        crate::ValueType::Bool => "bool",
        crate::ValueType::String => "string",
        crate::ValueType::Bytes => "bytes",
        crate::ValueType::Array => "array",
        crate::ValueType::Map => "map",
        crate::ValueType::Callable => "callable",
    }
}

fn collect_function_decl_lines(stmts: &[Stmt]) -> HashMap<u16, u32> {
    let mut lines = HashMap::new();
    record_function_decl_lines(stmts, &mut lines);
    lines
}

fn record_function_decl_lines(stmts: &[Stmt], lines: &mut HashMap<u16, u32>) {
    for stmt in stmts {
        match stmt {
            Stmt::FuncDecl { index, line, .. } => {
                lines.insert(*index, *line);
            }
            Stmt::IfElse {
                then_branch,
                else_branch,
                ..
            } => {
                record_function_decl_lines(then_branch, lines);
                record_function_decl_lines(else_branch, lines);
            }
            Stmt::For {
                init, post, body, ..
            } => {
                record_function_decl_lines(std::slice::from_ref(init.as_ref()), lines);
                record_function_decl_lines(std::slice::from_ref(post.as_ref()), lines);
                record_function_decl_lines(body, lines);
            }
            Stmt::While { body, .. } => {
                record_function_decl_lines(body, lines);
            }
            Stmt::Noop { .. }
            | Stmt::Let { .. }
            | Stmt::Assign { .. }
            | Stmt::ClosureLet { .. }
            | Stmt::Expr { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. }
            | Stmt::Drop { .. } => {}
        }
    }
}

fn function_scope_last_line(function_impl: &FunctionImpl) -> Option<u32> {
    let stmt_last_line = function_impl.body_stmts.last().map(stmt_source_line);
    match stmt_last_line {
        Some(line) => Some(line.max(function_impl.body_expr_line)),
        None if function_impl.body_expr_line > 0 => Some(function_impl.body_expr_line),
        None => None,
    }
}

fn find_local_name_span(
    source_map: &SourceMap,
    source_id: u32,
    line: usize,
    name: &str,
) -> Option<crate::compiler::source_map::Span> {
    let file = source_map.file(source_id)?;
    let line_range = file.line_span(line)?;
    let line_text = file.line_text(line)?;
    let mut search_start = 0usize;
    while let Some(relative) = line_text[search_start..].find(name) {
        let start = search_start + relative;
        let end = start + name.len();
        let prev_ok = start == 0
            || !line_text[..start]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        let next_ok =
            end == line_text.len() || !line_text[end..].chars().next().is_some_and(is_ident_char);
        if prev_ok && next_ok {
            return Some(crate::compiler::source_map::Span::new(
                source_id,
                line_range.start + start,
                line_range.start + end,
            ));
        }
        search_start = end;
    }
    None
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

pub fn compile_source_for_repl(source: &str) -> Result<CompiledProgram, SourceError> {
    compile_source_for_repl_with_locals(source, &[]).map(|compiled| compiled.compiled)
}

pub fn compile_source_for_repl_with_locals(
    source: &str,
    predefined_locals: &[ReplLocalBinding],
) -> Result<CompiledReplProgram, SourceError> {
    let source_owned = source.to_string();
    let predefined_locals = predefined_locals.to_vec();
    run_with_compiler_stack(move || {
        compile_source_for_repl_with_locals_impl(
            &source_owned,
            &predefined_locals,
            &[],
            &CompileSourceFileOptions::default(),
        )
    })
}

pub fn compile_source_for_repl_with_state(
    source: &str,
    predefined_locals: &[ReplLocalState],
) -> Result<CompiledReplProgram, SourceError> {
    compile_source_for_repl_with_state_and_options(
        source,
        predefined_locals,
        CompileSourceFileOptions::default(),
    )
}

/// Compile the supported RustScript REPL frontend with an explicit catalog.
/// Persisted-local semantics and strict ownership admission are unchanged.
/// Module overrides and selected module producers use the generic checked
/// admission pipeline. The executable snippet root remains native RustScript;
/// registration alone never selects a file producer. Guest callables remain
/// program-owned and resource handles remain scoped to their VM arena.
pub fn compile_source_for_repl_with_state_and_options(
    source: &str,
    predefined_locals: &[ReplLocalState],
    options: CompileSourceFileOptions,
) -> Result<CompiledReplProgram, SourceError> {
    let source_owned = source.to_string();
    let predefined_locals = predefined_locals.to_vec();
    run_with_compiler_stack(move || {
        let bindings = predefined_locals
            .iter()
            .map(|state| state.binding.clone())
            .collect::<Vec<_>>();
        let moved_names = predefined_locals
            .iter()
            .filter(|state| state.moved)
            .map(|state| state.binding.name.clone())
            .collect::<Vec<_>>();
        compile_source_for_repl_with_locals_impl(&source_owned, &bindings, &moved_names, &options)
    })
}

pub fn compile_source_with_flavor(
    source: &str,
    flavor: SourceFlavor,
) -> Result<CompiledProgram, SourceError> {
    compile_source_with_flavor_and_behavior(source, flavor, CompileBehavior::DEFAULT)
}

pub fn compile_source_with_flavor_and_options(
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        compile_source_with_flavor_and_options_impl(&source_owned, flavor, &options)
    })
}

pub fn compile_source_at_path_with_flavor_and_options(
    path: impl AsRef<Path>,
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    let source_owned = source.to_string();
    run_with_compiler_stack(move || {
        compile_source_at_path_with_flavor_and_options_impl(&path, &source_owned, flavor, &options)
    })
}

fn compile_source_with_flavor_and_behavior(
    source: &str,
    flavor: SourceFlavor,
    behavior: CompileBehavior,
) -> Result<CompiledProgram, SourceError> {
    let owned_source = source.to_string();
    run_with_compiler_stack(move || {
        compile_source_with_flavor_impl(&owned_source, flavor, behavior)
    })
}

fn compile_source_for_repl_with_locals_impl(
    source: &str,
    predefined_locals: &[ReplLocalBinding],
    moved_names: &[String],
    options: &CompileSourceFileOptions,
) -> Result<CompiledReplProgram, SourceError> {
    let effective = default_http_compile_catalog_options(SourceFlavor::RustScript, options);
    let compile = || -> Result<CompiledReplProgram, SourcePathError> {
        let path = virtual_inmemory_entry_path(SourceFlavor::RustScript, &effective)?;
        let loaded = super::source_loader::load_units_with_entry_locals(
            &path,
            SourceFlavor::RustScript,
            source,
            &effective,
            None,
            Some(predefined_locals),
        )?;
        let bindings = loaded.repl_bindings;
        let policy = frontend_policy_for_flavor(SourceFlavor::RustScript, &effective)?;
        let prepared = prepare_typed_units_with_entry(
            loaded.units,
            loaded.sources,
            policy,
            SourceFlavor::RustScript,
            &effective,
            UnitPreparation {
                behavior: CompileBehavior::REPL,
                module_graph: Some(loaded.module_graph),
                repl: Some((predefined_locals, moved_names)),
            },
        )?;
        let result_schema = typing::root_expression_result_schema(
            &prepared.ir,
            policy.typing_mode,
            &prepared.entry_local_types,
        );
        let debug_ranges = collect_named_local_debug_ranges(&prepared.ir);
        let (compiled, root_projection) = compile_owned_ir_with_root_projection(
            source.to_string(),
            prepared.owned_ir,
            &prepared.entry_local_types,
            policy.typing_mode,
            policy.ownership_checking,
            debug_ranges,
            LocalLayoutPolicy::PersistentRoots(&bindings),
        )
        .map_err(|error| SourcePathError::SourceWithMap {
            error,
            sources: prepared.sources,
        })?;
        let mut bindings = bindings;
        for binding in &mut bindings {
            let fact = compiled
                .program
                .debug
                .as_ref()
                .and_then(|debug| debug.local_index(&binding.name))
                .and_then(|slot| {
                    root_projection
                        .iter()
                        .find(|fact| fact.slot == u16::from(slot))
                })
                .ok_or_else(|| {
                    SourcePathError::Source(SourceError::Parse(ParseError::new(format!(
                        "missing final root projection for '{}'",
                        binding.name
                    ))))
                })?;
            binding.schema = fact.schema.clone();
            binding.optional = fact.optional;
        }
        Ok(CompiledReplProgram {
            compiled,
            bindings,
            result_schema,
        })
    };
    compile().map_err(|error| match error {
        SourcePathError::Source(error) | SourcePathError::SourceWithMap { error, .. } => error,
        other => SourceError::Parse(ParseError::new(other.to_string())),
    })
}

fn build_entry_local_availability(
    parsed: &FrontendIr,
    predefined_locals: &[ReplLocalBinding],
    moved_names: &[String],
) -> Vec<lifetime::EntryLocalAvailability> {
    let predefined_by_name = predefined_locals
        .iter()
        .map(|binding| (binding.name.as_str(), binding))
        .collect::<HashMap<_, _>>();
    parsed
        .local_bindings
        .iter()
        .filter_map(|(name, slot)| {
            let binding = predefined_by_name.get(name.as_str()).copied()?;
            let schema = binding
                .schema
                .as_ref()
                .map(|schema| schema.split_optional().0);
            // A resource-containing entry local is move-only: never copyable,
            // always movable (ownership transfers instead of duplicating the
            // underlying handle).
            let owned = schema.as_ref().is_some_and(TypeSchema::contains_resource);
            let copyable = !owned
                && matches!(
                    schema,
                    Some(
                        TypeSchema::Null
                            | TypeSchema::Int
                            | TypeSchema::Float
                            | TypeSchema::Number
                            | TypeSchema::Bool
                    )
                );
            let movable = owned || matches!(schema, Some(TypeSchema::String | TypeSchema::Bytes));
            Some(lifetime::EntryLocalAvailability {
                slot: *slot,
                copyable,
                movable,
                moved: moved_names.iter().any(|moved| moved == name),
            })
        })
        .collect()
}

fn build_entry_local_types(
    parsed: &FrontendIr,
    predefined_locals: &[ReplLocalBinding],
) -> Vec<typing::EntryLocalType> {
    let predefined_by_name = predefined_locals
        .iter()
        .map(|binding| (binding.name.as_str(), binding))
        .collect::<HashMap<_, _>>();
    parsed
        .local_bindings
        .iter()
        .filter_map(|(name, slot)| {
            let binding = predefined_by_name.get(name.as_str())?;
            let (schema, schema_optional) = binding
                .schema
                .clone()
                .map(|schema| schema.split_optional())
                .map(|(schema, optional)| (Some(schema), optional))
                .unwrap_or((None, false));
            Some(typing::EntryLocalType {
                slot: *slot,
                schema,
                optional: binding.optional || schema_optional,
            })
        })
        .collect()
}

fn compile_source_with_flavor_impl(
    source: &str,
    flavor: SourceFlavor,
    behavior: CompileBehavior,
) -> Result<CompiledProgram, SourceError> {
    compile_source_with_flavor_capture_output(source, flavor, behavior, None)
}

fn compile_source_with_flavor_capture_output(
    source: &str,
    flavor: SourceFlavor,
    behavior: CompileBehavior,
    certification: Option<&mut super::capture_certification::CaptureCertification>,
) -> Result<CompiledProgram, SourceError> {
    let mut source_map = SourceMap::new();
    let source_id = source_map.add_source("<source>", source.to_string());
    let effective =
        default_http_compile_catalog_options(flavor, &CompileSourceFileOptions::default());
    let parsed =
        frontends::parse_source_for_compile(source, flavor, &effective).map_err(|err| {
            SourceError::Parse(err.with_line_span_from_source(&source_map, source_id))
        })?;
    let policy = frontend_policy_for_flavor(flavor, &effective)
        .map_err(|err| SourceError::Parse(ParseError::new(err.to_string())))?;
    // The registered standalone source owns this parse. Keep its identity
    // private so ordinary diagnostic source metadata remains unchanged.
    let capture_source_policies =
        HashMap::from([("<source>".to_owned(), policy.ownership_checking)]);
    match compile_parsed_output_with_capture_output(
        source.to_string(),
        parsed,
        &[],
        &[],
        behavior,
        policy.typing_mode,
        policy.ownership_checking,
        certification,
        Some(
            super::capture_certification::CaptureProducerPolicies::Standalone {
                source: "<source>",
                policies: &capture_source_policies,
            },
        ),
        if matches!(flavor, SourceFlavor::RustScript) {
            typing::MapStoreScope::RustScript
        } else {
            typing::MapStoreScope::Legacy
        },
    ) {
        Err(SourceError::Parse(err)) => Err(SourceError::Parse(
            err.with_line_span_from_source(&source_map, source_id),
        )),
        other => other,
    }
}

fn compile_loaded_units(
    source: String,
    units: Vec<ParsedUnit>,
    policy: FrontendPolicy,
    module_graph: ModuleGraph,
    sources: SourceMap,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    compile_loaded_units_with_capture_output(
        source,
        units,
        policy,
        module_graph,
        sources,
        flavor,
        options,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_loaded_units_with_capture_output(
    source: String,
    units: Vec<ParsedUnit>,
    policy: FrontendPolicy,
    module_graph: ModuleGraph,
    sources: SourceMap,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
    certification: Option<&mut super::capture_certification::CaptureCertification>,
) -> Result<CompiledProgram, SourcePathError> {
    let prepared = prepare_typed_units(
        units,
        sources,
        policy,
        flavor,
        options,
        CompileBehavior::DEFAULT,
        Some(module_graph),
    )?;
    let local_debug_ranges = collect_named_local_debug_ranges(&prepared.ir);
    let owned_ir = prepared.owned_ir;
    let sources = prepared.sources;
    compile_owned_ir_with_capture_output(
        source,
        owned_ir,
        &[],
        policy.typing_mode,
        policy.ownership_checking,
        local_debug_ranges,
        LocalLayoutPolicy::Compact,
        certification,
        Some(
            super::capture_certification::CaptureProducerPolicies::Linked(
                &prepared.capture_source_policies,
            ),
        ),
    )
    .map(|(compiled, _)| compiled)
    .map_err(|error| SourcePathError::SourceWithMap { error, sources })
}

fn compile_source_with_flavor_and_options_impl(
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    // Explicit catalogs are forwarded unchanged. Otherwise the HTTP catalog is
    // installed so `http::client::sse` named structs and function schemas are
    // available without converting `io::` / `sqlite::` / `jit::` builtins.
    let effective = default_http_compile_catalog_options(flavor, options);

    compile_source_with_flavor_and_options_pipeline(source, flavor, &effective)
}

/// Runs the module-loading compile pipeline for a source string with the
/// given options (already carrying an effective catalog).
fn compile_source_with_flavor_and_options_pipeline(
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let policy = frontend_policy_for_flavor(flavor, options)?;
    let path = virtual_inmemory_entry_path(flavor, options)?;
    let loaded = load_units_for_source_file_with_context(&path, flavor, source, options, None)?;
    compile_loaded_units(
        source.to_string(),
        loaded.units,
        policy,
        loaded.module_graph,
        loaded.sources,
        flavor,
        options,
    )
}

/// Attach the authoritative standard catalog for analysis when the runtime
/// surface is enabled and the caller did not supply a custom catalog. Explicit
/// catalogs remain unchanged.
fn default_standard_catalog_options(
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> CompileSourceFileOptions {
    if matches!(flavor, SourceFlavor::Plugin(_)) {
        return options.clone();
    }
    #[cfg(feature = "runtime")]
    {
        let mut effective = options.clone();
        if effective.host_api_catalog().is_none() {
            effective.set_host_api_catalog(crate::builtins::runtime::standard_host_catalog());
        }
        effective
    }
    #[cfg(not(feature = "runtime"))]
    {
        options.clone()
    }
}

/// Attach the HTTP catalog on bytecode compile when the HTTP surface is on and
/// the caller did not supply a custom catalog. This installs SSE named structs
/// and function schemas without pulling `io::` / `sqlite::` / `jit::` into
/// catalog host imports.
fn default_http_compile_catalog_options(
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> CompileSourceFileOptions {
    if matches!(flavor, SourceFlavor::Plugin(_)) {
        return options.clone();
    }
    #[cfg(all(feature = "http-client", not(target_family = "wasm")))]
    {
        let mut effective = options.clone();
        if effective.host_api_catalog().is_none() {
            effective.set_host_api_catalog(crate::builtins::runtime::http::http_host_catalog());
        }
        effective
    }
    #[cfg(not(all(feature = "http-client", not(target_family = "wasm"))))]
    {
        options.clone()
    }
}

/// The default catalog for semantic analysis when no custom catalog is
/// supplied. Legacy builtin names remain handled by the builtin catalog;
/// explicit host catalogs provide resource-aware resolution.
fn default_analyze_catalog() -> Arc<HostApiCatalog> {
    Arc::new(
        crate::host_api::HostApiBuilder::new()
            .build()
            .expect("default catalog"),
    )
}

fn compile_source_at_path_with_flavor_and_options_impl(
    path: &Path,
    source: &str,
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let effective = default_http_compile_catalog_options(flavor, options);
    let policy = frontend_policy_for_flavor(flavor, &effective)?;
    let loaded = load_units_for_source_file(path, flavor, source, &effective)?;
    compile_loaded_units(
        source.to_string(),
        loaded.units,
        policy,
        loaded.module_graph,
        loaded.sources,
        flavor,
        &effective,
    )
}

fn virtual_inmemory_entry_path(
    flavor: SourceFlavor,
    options: &CompileSourceFileOptions,
) -> Result<PathBuf, SourcePathError> {
    let extension = match flavor {
        SourceFlavor::RustScript => "rss",
        SourceFlavor::Plugin(_) => {
            let plugin = options
                .source_plugin_for_flavor(flavor)
                .ok_or(SourcePathError::MissingFrontendPlugin(flavor))?;
            plugin
                .descriptor()
                .extensions
                .first()
                .copied()
                .ok_or(SourcePathError::MissingExtension)?
        }
    };
    Ok(PathBuf::from("__pd_vm_inmemory__").join(format!("main.{extension}")))
}

/// Compiles through the ordinary module/host/ownership pipeline, retaining
/// compiler-issued capture facts separately from the unchanged Program.
pub fn compile_source_with_flavor_and_options_with_capture_certification(
    source: &str,
    flavor: SourceFlavor,
    options: CompileSourceFileOptions,
) -> Result<super::CertifiedCompilation, SourcePathError> {
    let source = source.to_owned();
    run_with_compiler_stack(move || {
        let effective = default_http_compile_catalog_options(flavor, &options);
        let policy = frontend_policy_for_flavor(flavor, &effective)?;
        let path = virtual_inmemory_entry_path(flavor, &effective)?;
        let loaded =
            load_units_for_source_file_with_context(&path, flavor, &source, &effective, None)?;
        let mut facts = Default::default();
        let compiled = compile_loaded_units_with_capture_output(
            source,
            loaded.units,
            policy,
            loaded.module_graph,
            loaded.sources,
            flavor,
            &effective,
            Some(&mut facts),
        )?;
        Ok(super::CertifiedCompilation { compiled, facts })
    })
}

/// Source-file counterpart, with the same options and errors as ordinary compilation.
pub fn compile_source_file_with_capture_certification_and_options(
    path: impl AsRef<Path>,
    options: CompileSourceFileOptions,
) -> Result<super::CertifiedCompilation, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    run_with_compiler_stack(move || {
        let flavor = SourceFlavor::from_path_with_options(&path, &options)?;
        let effective = default_http_compile_catalog_options(flavor, &options);
        let policy = frontend_policy_for_flavor(flavor, &effective)?;
        let source = std::fs::read_to_string(&path)?;
        let loaded = load_units_for_source_file(&path, flavor, &source, &effective)?;
        let mut facts = Default::default();
        let compiled = compile_loaded_units_with_capture_output(
            source,
            loaded.units,
            policy,
            loaded.module_graph,
            loaded.sources,
            flavor,
            &effective,
            Some(&mut facts),
        )?;
        Ok(super::CertifiedCompilation { compiled, facts })
    })
}

pub fn compile_source_file_with_capture_certification(
    path: impl AsRef<Path>,
) -> Result<super::CertifiedCompilation, SourcePathError> {
    compile_source_file_with_capture_certification_and_options(
        path,
        CompileSourceFileOptions::default(),
    )
}

pub fn compile_source_file(path: impl AsRef<Path>) -> Result<CompiledProgram, SourcePathError> {
    compile_source_file_with_options(path, CompileSourceFileOptions::default())
}

pub fn compile_source_file_with_options(
    path: impl AsRef<Path>,
    options: CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let path = path.as_ref().to_path_buf();
    run_with_compiler_stack(move || compile_source_file_impl(&path, &options))
}

fn compile_source_file_impl(
    path: &Path,
    options: &CompileSourceFileOptions,
) -> Result<CompiledProgram, SourcePathError> {
    let flavor = SourceFlavor::from_path_with_options(path, options)?;
    let effective = default_http_compile_catalog_options(flavor, options);
    let policy = frontend_policy_for_flavor(flavor, &effective)?;
    let source_raw = std::fs::read_to_string(path)?;
    let loaded = load_units_for_source_file(path, flavor, &source_raw, &effective)?;
    compile_loaded_units(
        source_raw,
        loaded.units,
        policy,
        loaded.module_graph,
        loaded.sources,
        flavor,
        &effective,
    )
}

fn run_with_compiler_stack<T, F>(f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    #[cfg(target_family = "wasm")]
    {
        f()
    }

    #[cfg(not(target_family = "wasm"))]
    {
        const COMPILER_STACK_SIZE: usize = 32 * 1024 * 1024;
        let handle = std::thread::Builder::new()
            .name("pd-vm-compile".to_string())
            .stack_size(COMPILER_STACK_SIZE)
            .spawn(f)
            .expect("failed to spawn compiler thread");
        match handle.join() {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use std::collections::BTreeSet;

    use crate::vm::Vm;

    use super::*;

    #[test]
    fn production_path_callable_use_facts_observed() {
        // Observe the milestone-5 classification through the real production
        // pipeline (parse -> module merge -> lifetime -> classification ->
        // Compiler) via the crate-internal test observation on
        // CompiledProgram. Facts must be keyed by resolved flat identity
        // and include the flow-aware dynamic-target and runtime-self facts;
        // allocation behavior stays untouched (every named function keeps
        // its prototype and hidden callable slot).
        let source = r#"
            fn direct_helper(x: int) -> int { x + 1 }
            pub fn exported_helper(x: int) -> int { x + 2 }
            fn stored_helper(x: int) -> int { x + 3 }
            fn flow_helper() -> int { 4 }
            fn consume(f) -> int { 1 }
            fn apply(f) -> int { f(1) }
            fn direct_recursive(n: int) -> int {
                if n <= 0 => { 0 } else => { direct_recursive(n - 1) }
            }
            let captured = 42;
            fn read_captured() -> int { captured }
            fn captured_walk(n: int) -> int {
                if n <= 0 => { captured } else => { captured_walk(n - 1) }
            }
            let stored = stored_helper;
            let a = flow_helper;
            let b = a;
            b();
            consume(stored_helper);
            apply(consume);
            direct_helper(1);
            exported_helper(1);
            direct_recursive(3);
            read_captured;
            captured_walk(2);
        "#;
        let compiled = compile_source(source).expect("classification program should compile");
        let observations = &compiled.callable_use_facts;
        let find = |name: &str| {
            observations
                .iter()
                .find(|observation| observation.name == name)
                .unwrap_or_else(|| panic!("observation for '{name}' missing: {observations:#?}"))
                .facts
        };
        assert_eq!(
            observations.len(),
            9,
            "every named script function must carry production-path facts"
        );
        assert_eq!(
            observations
                .iter()
                .map(|observation| observation.function_index)
                .collect::<BTreeSet<_>>()
                .len(),
            9,
            "facts must be keyed by distinct resolved flat identities"
        );

        let direct = find("direct_helper");
        assert!(direct.called_directly);
        assert!(!direct.referenced_as_value);
        assert!(!direct.exported);
        assert!(!direct.captures_environment);
        assert!(!direct.dynamic_target_required);
        assert!(!direct.runtime_self_required);
        assert!(!direct.requires_callable_slot());

        let exported = find("exported_helper");
        assert!(exported.called_directly);
        assert!(exported.exported);
        assert!(exported.requires_callable_slot());

        let stored = find("stored_helper");
        assert!(stored.referenced_as_value);
        assert!(
            !stored.dynamic_target_required,
            "passing a function value to a callee that never invokes it must not \
             mark a dynamic target (tracked flow only)"
        );
        assert!(stored.requires_callable_slot());

        let flow = find("flow_helper");
        assert!(flow.referenced_as_value);
        assert!(
            flow.dynamic_target_required,
            "the alias chain `let a = flow_helper; let b = a; b();` must propagate \
             to the dynamic invocation"
        );

        let consume = find("consume");
        assert!(consume.called_directly);
        assert!(
            consume.dynamic_target_required,
            "consume is passed to `apply`, whose parameter is dynamically invoked"
        );

        let recursive = find("direct_recursive");
        assert!(recursive.called_directly);
        assert!(!recursive.captures_environment);
        assert!(
            !recursive.runtime_self_required,
            "non-capturing direct recursion needs no runtime self identity"
        );
        assert!(!recursive.requires_callable_slot());

        let read_captured = find("read_captured");
        assert!(read_captured.captures_environment);
        assert!(!read_captured.runtime_self_required);

        let captured_walk = find("captured_walk");
        assert!(captured_walk.captures_environment);
        assert!(
            captured_walk.runtime_self_required,
            "capturing direct recursion retains the runtime self identity"
        );
        assert!(captured_walk.requires_callable_slot());

        // Milestone 6 lowering: every named function keeps its prototype;
        // direct-only functions (no value reference, export, capture, or
        // dynamic target) keep no hidden callable slot, while the
        // materialized functions retain their runtime self slot.
        assert_eq!(compiled.program.callable_prototypes.len(), 9);
        let self_slots = compiled
            .program
            .callable_prototypes
            .iter()
            .filter(|prototype| prototype.self_slot.is_some())
            .count();
        assert_eq!(
            self_slots, 6,
            "exported, stored, flow, consume, and both capturing functions stay materialized"
        );
        assert_eq!(
            compiled
                .program
                .callable_prototypes
                .iter()
                .filter(|prototype| prototype.self_slot.is_none())
                .count(),
            3,
            "direct_helper, apply, and direct_recursive are direct-only"
        );
        assert_eq!(compiled.program.root_callable_bindings.len(), 4);
        assert!(
            compiled
                .program
                .code
                .contains(&(crate::OpCode::CallScript as u8)),
            "direct-only call sites emit CallScript"
        );

        let mut vm = Vm::try_new(compiled.program).expect("test VM construction must not fail");
        let status = vm.run().expect("vm should run");
        assert_eq!(status, crate::vm::VmStatus::Halted);
    }

    #[test]
    fn production_path_module_merge_facts_follow_flat_indices() {
        // Two modules each declare a private `helper` plus a `pub run` that
        // calls it, merged through the real production pipeline. The
        // classification must attribute facts to distinct resolved flat
        // identities; assertions never parse the merged display names (a
        // mangling policy change must not affect them) and instead check
        // counts, index uniqueness, and the exported-vs-private semantic
        // facts.
        let options = CompileSourceFileOptions::new()
            .with_module_override_source(
                "a/util.rss",
                "pub fn run() { helper(); }\nfn helper() { 11; }\n",
            )
            .with_module_override_source(
                "b/util.rss",
                "pub fn run() { helper(); }\nfn helper() { 22; }\n",
            );
        let source = "use a::util as au;\nuse b::util as bu;\nau::run();\nbu::run();\n";
        let compiled =
            compile_source_with_flavor_and_options(source, SourceFlavor::RustScript, options)
                .expect("same-named module helpers should compile");

        let observations = &compiled.callable_use_facts;
        assert_eq!(
            observations.len(),
            4,
            "both modules' run and both same-named helpers must carry facts: {observations:#?}"
        );
        assert_eq!(
            observations
                .iter()
                .map(|observation| observation.function_index)
                .collect::<BTreeSet<_>>()
                .len(),
            4,
            "classification must be keyed by distinct resolved flat identities"
        );

        let runs = observations
            .iter()
            .filter(|observation| observation.facts.exported)
            .collect::<Vec<_>>();
        assert_eq!(runs.len(), 2, "both exported runs must survive the merge");
        for run in runs {
            assert!(run.facts.called_directly);
            assert!(run.facts.requires_callable_slot());
        }

        let helpers = observations
            .iter()
            .filter(|observation| !observation.facts.exported)
            .collect::<Vec<_>>();
        assert_eq!(
            helpers.len(),
            2,
            "both same-named private helpers must survive the merge"
        );
        for helper in helpers {
            assert!(
                helper.facts.called_directly,
                "each module's run calls its own same-named helper"
            );
            assert!(!helper.facts.dynamic_target_required);
            assert!(!helper.facts.requires_callable_slot());
        }

        // Milestone 6 allocation: every merged function keeps its prototype;
        // the same-named private helpers are direct-only (no hidden slot),
        // and both exported runs stay materialized and exported.
        assert_eq!(compiled.program.callable_prototypes.len(), 4);
        assert_eq!(
            compiled
                .program
                .callable_prototypes
                .iter()
                .filter(|prototype| prototype.self_slot.is_some())
                .count(),
            2,
            "both exported runs keep their runtime self slot"
        );
        assert_eq!(
            compiled
                .program
                .callable_prototypes
                .iter()
                .filter(|prototype| prototype.self_slot.is_none())
                .count(),
            2,
            "both same-named private helpers are direct-only"
        );
        assert_eq!(compiled.program.root_callable_bindings.len(), 2);
        assert_eq!(compiled.program.exported_callables.len(), 2);

        let mut vm = Vm::try_new(compiled.program).expect("test VM construction must not fail");
        let status = vm.run().expect("vm should run");
        assert_eq!(status, crate::vm::VmStatus::Halted);
    }

    #[test]
    fn rejected_host_return_diagnostics_keep_linked_provenance_and_independent_strict_admission() {
        let mut builder = crate::HostApiBuilder::new();
        builder.function(crate::HostFunctionSchema::with_return(
            "sample::probe",
            vec![crate::HostParamSchema::value(
                "value",
                crate::HostTypeSchema::Int,
            )],
            crate::HostTypeSchema::Int,
        ));
        let catalog = Arc::new(builder.build().unwrap());
        let options =
            || CompileSourceFileOptions::new().with_host_api_catalog(Arc::clone(&catalog));
        let source = "use sample;\nfn main() { sample::probe(\"wrong\"); }\n";
        let model = analyze_source_from_string_with_options("main.rss", source, options())
            .expect("failed host return retains its diagnostic model");
        assert_eq!(
            model.diagnostics().len(),
            1,
            "only the primary host rejection is published"
        );
        let host = model
            .diagnostics()
            .into_iter()
            .find(|diagnostic| diagnostic.message.contains("sample::probe"))
            .expect("primary host rejection is not masked by return inference");
        assert_eq!(
            model.sources().span_text(host.span.unwrap()),
            Some("sample::probe")
        );
        assert!(
            compile_source_at_path_with_flavor_and_options(
                "main.rss",
                source,
                SourceFlavor::RustScript,
                options(),
            )
            .is_err()
        );
        assert!(
            collect_inferred_local_type_hints_at_path_with_options(
                "main.rss",
                source,
                SourceFlavor::RustScript,
                options(),
            )
            .is_err()
        );
        let linked = "use a::util;\nfn run() { helper(); }\n";
        let options = || {
            options().with_module_override_source(
                "a/util.rss",
                "use sample;\npub fn helper() { sample::probe(\"wrong\"); }\n",
            )
        };
        let model = analyze_source_from_string_with_options("main.rss", linked, options())
            .expect("linked direct return dependency retains the host diagnostic");
        assert_eq!(
            model.diagnostics().len(),
            1,
            "dependent returns do not add cascade diagnostics"
        );
        let host = model
            .diagnostics()
            .into_iter()
            .find(|diagnostic| diagnostic.message.contains("sample::probe"))
            .unwrap();
        assert_eq!(host.span.unwrap().source_id, 1);
        assert_eq!(
            model.sources().span_text(host.span.unwrap()),
            Some("sample::probe")
        );
        assert!(
            compile_source_at_path_with_flavor_and_options(
                "main.rss",
                linked,
                SourceFlavor::RustScript,
                options(),
            )
            .is_err()
        );
        assert!(
            collect_inferred_local_type_hints_at_path_with_options(
                "main.rss",
                linked,
                SourceFlavor::RustScript,
                options(),
            )
            .is_err()
        );
        for invalid in [
            "use sample;\nfn main(value) { sample::probe(\"wrong\"); }\n",
            "use sample;\nfn main() { sample::probe(\"wrong\"); }\nfn independent(value) -> int { 1 }\n",
            "use sample;\nfn main() { sample::probe(\"wrong\"); }\nfn independent(value: unknown) -> int { 1 }\n",
        ] {
            assert!(
                analyze_source_from_string_with_options("main.rss", invalid, options()).is_err()
            );
        }
    }

    #[test]
    fn mixed_policy_root_statement_boundaries_survive_lifetime() {
        let source = "use self::dep; dep::value();";
        let options = CompileSourceFileOptions::new().with_module_override_source(
            "dep.rss",
            "let captured = 1; if captured == 1 { let a = 2; let b = 3; let c = 4; a + b + c; } let observer = || captured; observer(); pub fn value() -> int { 1 }",
        );
        let flavor = SourceFlavor::RustScript;
        let path = virtual_inmemory_entry_path(flavor, &options).unwrap();
        let loaded =
            load_units_for_source_file_with_context(&path, flavor, source, &options, None).unwrap();
        let prepared = prepare_typed_units(
            loaded.units,
            loaded.sources,
            frontend_policy_for_flavor(flavor, &options).unwrap(),
            flavor,
            &options,
            CompileBehavior::DEFAULT,
            Some(loaded.module_graph),
        )
        .unwrap();
        for (stage, ir) in [("admission", &prepared.ir), ("owned", &prepared.owned_ir)] {
            println!(
                "{stage}: stmts={} boundaries={}",
                ir.stmts.len(),
                ir.stmt_sources.len()
            );
            for (index, stmt) in ir.stmts.iter().enumerate() {
                println!(
                    "{stage}[{index}] source={:?} stmt={stmt:?}",
                    ir.stmt_sources.get(index)
                );
            }
        }
        assert_eq!(
            prepared.owned_ir.stmts.len(),
            prepared.owned_ir.stmt_sources.len()
        );
        let dependency = prepared.ir.stmt_sources[2].as_deref().unwrap();
        let assert_origins = |ir: &FrontendIr| {
            assert_eq!(ir.stmts.len(), ir.stmt_sources.len());
            let closure = ir
                .stmts
                .iter()
                .position(|stmt| {
                    matches!(
                        stmt,
                        Stmt::Let {
                            expr: Expr::Closure(_),
                            ..
                        }
                    )
                })
                .unwrap();
            assert_eq!(ir.stmt_sources[closure].as_deref(), Some(dependency));
            for (stmt, source) in ir.stmts.iter().zip(&ir.stmt_sources) {
                if matches!(stmt, Stmt::Drop { .. }) {
                    assert_eq!(source.as_deref(), Some(dependency));
                }
            }
        };
        assert_origins(&prepared.owned_ir);
        let owned = lifetime::enforce_source_availability_with_entry_locals(
            prepared.ir.clone(),
            &[],
            false,
            &[],
            &prepared.capture_source_policies,
            true,
            &prepared.sources,
            &[],
        )
        .unwrap();
        assert_origins(&owned);
    }

    #[test]
    fn linked_local_hints_order_by_source_without_erasing_dependency_provenance() {
        let source = "use a::util as util;\nlet value = util::identity(42);\n";
        let dependency = "pub fn identity(value: int) -> int { value }\n";
        let options =
            CompileSourceFileOptions::new().with_module_override_source("a/util.rss", dependency);
        let hints = collect_inferred_local_type_hints_with_options(
            source,
            SourceFlavor::RustScript,
            options,
        )
        .expect("linked hints retain both source owners");
        let values = hints
            .iter()
            .filter(|hint| hint.name == "value")
            .collect::<Vec<_>>();
        assert_eq!(
            values.len(),
            2,
            "root local and dependency parameter survive"
        );
        assert_eq!(values[0].span.unwrap().source_id, 0);
        assert_eq!(values[0].declared_line, Some(2));
        assert_eq!(values[0].last_line, Some(2));
        assert_eq!(values[1].span.unwrap().source_id, 1);
        assert_eq!(values[1].declared_line, Some(1));
        for (hint, text) in values.iter().zip([source, dependency]) {
            let span = hint.span.unwrap();
            assert_eq!(&text[span.lo..span.hi], "value");
            assert_eq!(hint.schema, Some(TypeSchema::Int));
        }
        assert_ne!(values[0].source_name, values[1].source_name);
    }

    #[test]
    fn native_ir_available_optional_sibling_after_normal_projection() {
        let source = "struct Entry { name: string, note: string? }\nlet entry: Entry = { name: \"first\" };\nlet name = entry.name;\nlet note = entry?.note;\nnote;\n";
        let mut parsed = crate::compiler::frontends::legacy_rss::parse(source).unwrap();
        // Native parser IR, with explicit language-neutral field intent.
        // Native `?.` syntax itself keeps its established value semantics.
        for stmt in &mut parsed.stmts {
            if let Stmt::Let {
                expr: Expr::OptionalGet {
                    field_projection, ..
                },
                ..
            } = stmt
            {
                *field_projection = true;
            }
        }
        let compiled = compile_parsed_output(
            source.to_string(),
            parsed,
            CompileBehavior::DEFAULT,
            TypingMode::Strict,
            true,
        )
        .unwrap_or_else(|error| panic!("native strict sibling projection: {error}"));
        let mut machine = crate::Vm::new(compiled.program);
        assert_eq!(machine.run().unwrap(), crate::VmStatus::Halted);
        let stack = machine.stack();
        assert_eq!(stack.len(), 1);
        match &stack[0] {
            crate::Value::Map(map) => {
                assert_eq!(
                    map.get(&crate::Value::string("tag")),
                    Some(&crate::Value::Bool(false))
                );
            }
            other => panic!("logical projection must yield None, found {other:?}"),
        }
    }

    #[test]
    fn native_ir_projection_detaches_present_child_without_inserting_absent_child() {
        for field in ["", ", note: null", ", note: \"ready\""] {
            let source = format!(
                "struct Entry {{ name: string, note: string? }}\nlet entry: Entry = {{ name: \"first\"{field} }};\nlet note = entry?.note;\nnote;"
            );
            let mut parsed = crate::compiler::frontends::legacy_rss::parse(&source).unwrap();
            let root = parsed
                .local_bindings
                .iter()
                .find(|(name, _)| name == "entry")
                .unwrap()
                .1;
            for stmt in &mut parsed.stmts {
                if let Stmt::Let {
                    expr:
                        Expr::OptionalGet {
                            field_projection, ..
                        },
                    ..
                } = stmt
                {
                    *field_projection = true;
                }
            }
            let compiled = compile_parsed_output(
                source,
                parsed,
                CompileBehavior::REPL,
                TypingMode::Strict,
                true,
            )
            .unwrap();
            let mut machine = crate::Vm::new(compiled.program);
            assert_eq!(machine.run().unwrap(), crate::VmStatus::Halted);
            let crate::Value::Map(record) = &machine.locals()[root as usize] else {
                panic!("record retained in REPL");
            };
            assert!(
                record.get(&crate::Value::string("note")).is_none(),
                "moved child must be removed: {record:?}"
            );
        }
    }

    #[test]
    fn native_ir_nested_optional_projection_detaches_noncopy_child() {
        let source = "struct Entry { note: string? }\nlet entry: Entry = { note: \"ready\" };\nlet note = (entry?.note).unwrap_or(\"fallback\");\nnote;";
        let mut parsed = crate::compiler::frontends::legacy_rss::parse(source).unwrap();
        let root = parsed
            .local_bindings
            .iter()
            .find(|(name, _)| name == "entry")
            .unwrap()
            .1;
        for stmt in &mut parsed.stmts {
            if let Stmt::Let {
                expr:
                    Expr::ResultMethod {
                        method: crate::compiler::ir::ResultMethod::UnwrapOr,
                        receiver,
                        ..
                    },
                ..
            } = stmt
                && let Expr::OptionalGet {
                    field_projection, ..
                } = receiver.as_mut()
            {
                *field_projection = true;
            }
        }
        let compiled = compile_parsed_output(
            source.to_string(),
            parsed,
            CompileBehavior::REPL,
            TypingMode::Strict,
            true,
        )
        .unwrap();
        let mut machine = crate::Vm::new(compiled.program);
        assert_eq!(machine.run().unwrap(), crate::VmStatus::Halted);
        assert_eq!(machine.stack(), &[crate::Value::string("ready")]);
        let crate::Value::Map(record) = &machine.locals()[root as usize] else {
            panic!("record retained in REPL");
        };
        assert!(record.get(&crate::Value::string("note")).is_none());
    }

    /// Runtime alias control for the nested projection test above: without
    /// explicit field-projection intent, native `?.` keeps value mode and
    /// the present non-copy child stays owned by the retained record. This
    /// distinguishes producer-intent detachment from an unconditional copy
    /// or alias change in the `unwrap_or` carrier.
    #[test]
    fn native_ir_nested_optional_value_mode_retains_child() {
        let source = "struct Entry { note: string? }\nlet entry: Entry = { note: \"ready\" };\nlet note = (entry?.note).unwrap_or(\"fallback\");\nnote;";
        let parsed = crate::compiler::frontends::legacy_rss::parse(source).unwrap();
        let root = parsed
            .local_bindings
            .iter()
            .find(|(name, _)| name == "entry")
            .unwrap()
            .1;
        let compiled = compile_parsed_output(
            source.to_string(),
            parsed,
            CompileBehavior::REPL,
            TypingMode::Strict,
            true,
        )
        .unwrap();
        let mut machine = crate::Vm::new(compiled.program);
        assert_eq!(machine.run().unwrap(), crate::VmStatus::Halted);
        assert_eq!(machine.stack(), &[crate::Value::string("ready")]);
        let crate::Value::Map(record) = &machine.locals()[root as usize] else {
            panic!("record retained in REPL");
        };
        assert_eq!(
            record.get(&crate::Value::string("note")),
            Some(&crate::Value::string("ready")),
            "value-mode `?.` retains container ownership: {record:?}"
        );
    }

    #[test]
    #[cfg(feature = "http-client")]
    fn ordered_argument_provenance_reaches_rejected_call_consumer() {
        let source = "use http; let request = http::request::new(\"GET\", \"http://127.0.0.1:1/x\"); http::response::status(&request);";
        let options = CompileSourceFileOptions::default()
            .with_host_api_catalog(crate::standard_host_catalog());
        let parsed =
            crate::compiler::frontends::parse_source(source, SourceFlavor::RustScript, &options)
                .unwrap();
        let index = parsed.parsed_semantic_index.as_ref().unwrap();
        let site = index
            .call_sites
            .iter()
            .find(|site| site.name == "http::response::status")
            .unwrap();
        let arguments = index
            .call_arguments
            .iter()
            .find(|args| args.call_id == site.id)
            .expect("ordered parser argument provenance");
        assert_eq!(
            &source[arguments.arguments[0].span.lo..arguments.arguments[0].span.hi],
            "&request"
        );
        assert_eq!(
            arguments.arguments[0].shape,
            super::super::ir::ParsedArgumentShape::Borrow
        );
        let (_, error, rejected) =
            typing::legalize_for_admission(parsed, TypingMode::DynamicHints, &[]);
        assert!(error.is_some());
        assert_eq!(
            rejected.len(),
            1,
            "one actual rejected host call: {rejected:?}; error={error:?}"
        );
    }

    #[test]
    #[cfg(feature = "http-client")]
    fn rejected_argument_missing_ambiguous_or_foreign_provenance_fails_closed() {
        let source = "use http; let request = http::request::new(\"GET\", \"http://127.0.0.1:1/x\"); http::response::status(&request);";
        let options = CompileSourceFileOptions::default()
            .with_host_api_catalog(crate::standard_host_catalog());
        for mode in 0..4 {
            let mut ir = crate::compiler::frontends::parse_source(
                source,
                SourceFlavor::RustScript,
                &options,
            )
            .unwrap();
            ir.stmt_sources = vec![Some("main.rss".into()); ir.stmts.len()];
            let (mut ir, error, rejections) =
                typing::legalize_for_admission(ir, TypingMode::DynamicHints, &[]);
            assert!(error.is_some());
            let facts = typing::infer_types(&ir, TypingMode::DynamicHints, &[]);
            let owned = facts
                .local_schemas
                .iter()
                .map(|schema| schema.as_ref().is_some_and(TypeSchema::contains_resource))
                .collect::<Vec<_>>();
            let index = ir.parsed_semantic_index.as_mut().unwrap();
            match mode {
                0 => {}
                1 => index.call_arguments.clear(),
                2 => {
                    let duplicate = index.call_arguments.last().unwrap().clone();
                    index.call_arguments.push(duplicate);
                }
                _ => {
                    for site in &mut index.call_arguments {
                        site.callee_span.source_id = 42;
                    }
                }
            }
            let mut sources = SourceMap::new();
            sources.add_source("main.rss", source);
            let result = lifetime::enforce_source_availability_with_entry_locals(
                ir,
                &[],
                false,
                &owned,
                &HashMap::new(),
                true,
                &sources,
                &rejections,
            );
            if mode == 0 {
                assert!(result.is_ok(), "exact provenance: {result:?}");
            } else {
                assert_eq!(
                    result.unwrap_err().code.as_deref(),
                    Some("E_OWNERSHIP_BORROW_ESCAPE"),
                    "mode {mode}"
                );
            }
        }
    }

    #[test]
    #[cfg(feature = "http-client")]
    fn parser_argument_ordinals_wrappers_and_nested_ids_use_original_source_spans() {
        let source = "use http; let mut request = http::request::new(\"GET\", \"http://127.0.0.1:1/x\"); http::request::set_header(&mut request, \"é\", http::response::status(&request));";
        let options = CompileSourceFileOptions::default()
            .with_host_api_catalog(crate::standard_host_catalog());
        let parsed =
            crate::compiler::frontends::parse_source(source, SourceFlavor::RustScript, &options)
                .unwrap();
        let index = parsed.parsed_semantic_index.unwrap();
        let outer = index
            .call_sites
            .iter()
            .find(|site| site.name == "http::request::set_header")
            .unwrap();
        let inner = index
            .call_sites
            .iter()
            .find(|site| site.name == "http::response::status")
            .unwrap();
        assert_ne!(outer.id, inner.id);
        let args = index
            .call_arguments
            .iter()
            .find(|args| args.call_id == outer.id)
            .unwrap();
        assert_eq!(args.callee_span, outer.callee_span);
        assert_eq!(args.expr_span, outer.expr_span);
        assert_eq!(
            args.arguments
                .iter()
                .map(|arg| &source[arg.span.lo..arg.span.hi])
                .collect::<Vec<_>>(),
            vec!["&mut request", "\"é\"", "http::response::status(&request)"]
        );
        assert!(
            args.arguments
                .iter()
                .all(|arg| arg.span.source_id == outer.callee_span.source_id)
        );
        assert_eq!(
            args.arguments[0].shape,
            super::super::ir::ParsedArgumentShape::BorrowMut
        );
        let args = index
            .call_arguments
            .iter()
            .find(|args| args.call_id == inner.id)
            .unwrap();
        assert_eq!(
            &source[args.arguments[0].span.lo..args.arguments[0].span.hi],
            "&request"
        );
    }

    #[test]
    fn strict_non_concrete_struct_diagnostic_carries_exact_decl_span() {
        // Strict typing rejects struct schemas whose fields are not fully
        // concrete. The diagnostic must carry the exact parser-origin span of
        // the struct declaration (its name identifier), resolved from the
        // `StructDeclSite` provenance recorded by the parser — never a
        // line-wide guess or source-text scan. Normal parse always yields
        // fully-concrete struct schemas (or rejects `unknown` earlier), so a
        // non-concrete schema models the other owner of the IR: a plugin or
        // lowered unit that feeds a `struct_schemas` entry whose field type
        // did not resolve. The provenance carrier and the resolver branch we
        // exercise are the same production path.
        let options = CompileSourceFileOptions::default();
        let mut ir = crate::compiler::frontends::parse_source(
            "struct Foo {\n    x: int\n}\n",
            SourceFlavor::RustScript,
            &options,
        )
        .expect("struct source parses");
        // The parser recorded a struct declaration site with the exact ident
        // span of the struct name token.
        let index = ir.parsed_semantic_index.as_mut().expect("parse provenance");
        let foo_site = index
            .struct_decls
            .iter()
            .find(|site| site.name == "Foo")
            .expect("Foo decl site recorded");
        let ident_span = foo_site.ident_span;
        // Pin the provenance to the real `Foo` name token in the source.
        assert_eq!(
            ident_span.lo,
            "struct Foo {\n    x: int\n}\n"
                .find("Foo")
                .expect("Foo offset"),
            "provenance ident span must point at the Foo name token"
        );
        assert_eq!(ident_span.len(), 3, "ident span covers exactly 'Foo'");

        // Simulate a plugin/lowered IR where the field type did not resolve to
        // a concrete schema, so the strict gate fires. The provenance site is
        // unchanged and still points at the real declaration.
        let foo_schema = ir.struct_schemas.get_mut("Foo").expect("Foo schema");
        foo_schema.body_schema = crate::compiler::ir::TypeSchema::Object(
            std::iter::once(("x".to_string(), crate::compiler::ir::TypeSchema::Unknown)).collect(),
        );

        let type_info = typing::infer_types(&ir, TypingMode::Strict, &[]);
        let err = enforce_strict_type_resolution(&ir, &type_info)
            .expect_err("non-concrete struct schema must be rejected in strict mode");
        match err {
            CompileError::StrictTypingRequired { span, .. } => {
                let span =
                    span.expect("strict struct diagnostic must carry the exact declaration span");
                assert_eq!(
                    (span.lo, span.hi),
                    (ident_span.lo, ident_span.hi),
                    "diagnostic must slice exactly the struct name identifier"
                );
            }
            other => panic!("expected StrictTypingRequired for struct, got {other:?}"),
        }
    }
}
