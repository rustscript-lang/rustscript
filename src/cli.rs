use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate as vm;

use crate::{
    CallOutcome, CallReturn, CompileSourceFileOptions, Debugger, DisassembleOptions, JitConfig,
    OpCode, Program, ReplLocalBinding, SourceFlavor, SourceMap, SourcePathError, Value, Vm,
    VmError, VmRecording, VmStatus, builtin_namespace_specs, compile_source_file_with_options,
    disassemble_vmbc_with_options, encode_program, format_source_with_flavor_and_options,
    render_source_error, render_vm_error, replay_recording_stdio,
};
use crate::{HostFunctionRegistry, HostImport};
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

#[cfg(test)]
#[path = "cli_capture_certification_tests.rs"]
mod capture_certification_tests;

pub struct CliRuntime {
    pub binary_name: &'static str,
    pub default_source: &'static str,
    pub compile_options: fn() -> CompileSourceFileOptions,
}

impl Default for CliRuntime {
    fn default() -> Self {
        Self {
            binary_name: "pd-vm-run",
            default_source: "examples/example.rss",
            compile_options: CompileSourceFileOptions::default,
        }
    }
}

type VmInitializer<'a> = Box<dyn Fn(&mut Vm) -> crate::VmResult<()> + 'a>;

/// Embedding-owned compiler catalog and fresh registry factory.
///
/// The factory is called once for each VM. Return a fresh registry to keep its
/// binding-plan cache scoped to that VM; cloning a shared registry deliberately
/// retains the caller's existing cache and handler captures. Initialization runs
/// after exact binding and before any guest code. Failure drops the entire VM,
/// including partially initialized resources. This configuration owns no global state.
pub struct CliHostServices<'a> {
    catalog: Option<std::sync::Arc<crate::HostApiCatalog>>,
    registry_factory: Box<dyn Fn() -> crate::VmResult<HostFunctionRegistry> + 'a>,
    vm_init: VmInitializer<'a>,
    legacy: bool,
    source_capture_certification: bool,
}

impl<'a> CliHostServices<'a> {
    pub fn new(
        catalog: std::sync::Arc<crate::HostApiCatalog>,
        registry_factory: impl Fn() -> crate::VmResult<HostFunctionRegistry> + 'a,
    ) -> Self {
        Self {
            catalog: Some(catalog),
            registry_factory: Box::new(registry_factory),
            vm_init: Box::new(|_| Ok(())),
            legacy: false,
            source_capture_certification: false,
        }
    }

    pub fn with_vm_init(mut self, init: impl Fn(&mut Vm) -> crate::VmResult<()> + 'a) -> Self {
        self.vm_init = Box::new(init);
        self
    }

    /// Retain compiler-issued capture facts when executing source files.
    ///
    /// Admission still follows each source producer's ownership policy. REPL,
    /// VMBC and standalone AOT remain uncertified; successful companion AOT
    /// loading retains its existing authority revocation. A native frame may
    /// still lack a checked capture relation; retaining source facts never
    /// fabricates runtime owner authority. Defaults are unchanged.
    pub fn with_capture_certification(mut self) -> Self {
        self.source_capture_certification = true;
        self
    }

    /// Explicit options must describe the same catalog; they are never merged or replaced.
    pub fn compile_options(
        &self,
        mut options: CompileSourceFileOptions,
    ) -> Result<CompileSourceFileOptions, io::Error> {
        if let Some(catalog) = &self.catalog {
            if let Some(explicit) = options.host_api_catalog()
                && explicit.as_ref() != catalog.as_ref()
            {
                return Err(io::Error::other(
                    "CLI compiler catalog conflicts with host services",
                ));
            }
            options.set_host_api_catalog(std::sync::Arc::clone(catalog));
        }
        Ok(options)
    }

    fn initialize_vm(&self, vm: &mut Vm) -> Result<(), io::Error> {
        if self.legacy {
            let imports = vm.program().imports.clone();
            register_imports(vm, &imports)?;
        } else {
            if let Some(catalog) = &self.catalog {
                for schema in vm.program().host_import_schemas.iter().flatten() {
                    if !crate::catalog_import_schemas(catalog, &schema.name).contains(schema) {
                        return Err(io::Error::other(format!(
                            "host import '{}' conflicts with CLI services catalog",
                            schema.name
                        )));
                    }
                }
            }
            let registry = (self.registry_factory)().map_err(io::Error::other)?;
            registry.bind_vm_cached(vm).map_err(io::Error::other)?;
        }
        (self.vm_init)(vm).map_err(io::Error::other)
    }
}

impl Default for CliHostServices<'_> {
    fn default() -> Self {
        Self {
            catalog: None,
            registry_factory: Box::new(|| Ok(cli_host_registry().clone())),
            vm_init: Box::new(|_| Ok(())),
            legacy: true,
            source_capture_certification: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliConfig {
    source: Option<String>,
    emit_vmbc_path: Option<String>,
    epoch_check_interval: Option<u32>,
    disasm_vmbc_path: Option<String>,
    record_path: Option<String>,
    view_recording_path: Option<String>,
    show_source: bool,
    fmt: bool,
    fmt_check: bool,
    repl: bool,
    debug: bool,
    tcp_addr: Option<String>,
    stop_on_entry: bool,
    aot: bool,
    aot_dump: bool,
    aot_save_path: Option<String>,
    aot_load_path: Option<String>,
    jit_dump: bool,
    jit_dump_show_machine_code: bool,
    jit_hot_loop_threshold: Option<u32>,
    max_call_depth: Option<usize>,
    fuel: Option<u64>,
    epoch_deadline: Option<u64>,
    help: bool,
    version: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            source: None,
            emit_vmbc_path: None,
            epoch_check_interval: None,
            disasm_vmbc_path: None,
            record_path: None,
            view_recording_path: None,
            show_source: false,
            fmt: false,
            fmt_check: false,
            repl: false,
            debug: false,
            tcp_addr: None,
            stop_on_entry: true,
            aot: false,
            aot_dump: false,
            aot_save_path: None,
            aot_load_path: None,
            jit_dump: false,
            jit_dump_show_machine_code: true,
            jit_hot_loop_threshold: None,
            max_call_depth: None,
            fuel: None,
            epoch_deadline: None,
            help: false,
            version: false,
        }
    }
}

/// Selects how a CLI entry binds a VM's host imports.
///
/// The legacy entry keeps the historical schema-less CLI registry and REPL.
/// The file runner entry binds through the host callback and the full catalog
/// schemas carried by the compiled program.
#[derive(Clone, Copy)]
enum CliHostBinding {
    Legacy,
    FileRunner(fn(&mut HostFunctionRegistry) -> vm::VmResult<()>),
}

impl CliHostBinding {
    fn is_file_runner(self) -> bool {
        matches!(self, Self::FileRunner(_))
    }
}

pub fn main(runtime: CliRuntime) -> Result<(), Box<dyn std::error::Error>> {
    main_with_services(runtime, CliHostServices::default())
}

/// Process entrypoint with embedding-owned host services; retains CLI exit behavior.
pub fn main_with_services(
    runtime: CliRuntime,
    services: CliHostServices<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(err) = run_with_args(&runtime, &args, &services) {
        eprintln!("{err}");
        std::process::exit(1);
    }
    Ok(())
}

/// Run explicit CLI arguments without terminating the embedding process.
pub fn run_with_args(
    runtime: &CliRuntime,
    args: &[String],
    services: &CliHostServices<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_cli_with_args(runtime, args, services, CliHostBinding::Legacy)
}

/// Runs the file-oriented CLI surface.
///
/// The runner never starts the RustScript REPL, requires an explicit source
/// path for source execution, and binds host imports exactly once through
/// `register` plus the program's full catalog schemas.
pub fn main_file_runner(
    runtime: CliRuntime,
    register: fn(&mut HostFunctionRegistry) -> vm::VmResult<()>,
) -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_main_with_args(&runtime, &args, CliHostBinding::FileRunner(register))
}

fn run_main_with_args(
    runtime: &CliRuntime,
    args: &[String],
    host_binding: CliHostBinding,
) -> Result<(), Box<dyn std::error::Error>> {
    run_cli_with_args(runtime, args, &CliHostServices::default(), host_binding)
}

fn run_cli_with_args(
    runtime: &CliRuntime,
    args: &[String],
    services: &CliHostServices<'_>,
    host_binding: CliHostBinding,
) -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_cli_args(args).map_err(io::Error::other)?;
    if host_binding.is_file_runner() && cli.repl {
        return Err(io::Error::other(
            "file runner mode requires a source path; REPL mode is not available",
        )
        .into());
    }
    if cli.version {
        println!("{}", binary_version_text(runtime.binary_name));
        return Ok(());
    }
    if cli.help {
        print_usage(runtime.binary_name, host_binding.is_file_runner());
        return Ok(());
    }
    let options = services.compile_options((runtime.compile_options)())?;
    if cli.fmt {
        return run_fmt(&cli, runtime, &options);
    }
    if cli.repl {
        return run_repl_with_options(options, services);
    }
    if let Some(input_path) = cli.disasm_vmbc_path.as_ref() {
        let bytes = std::fs::read(input_path)?;
        let listing = disassemble_vmbc_with_options(
            &bytes,
            DisassembleOptions {
                show_source: cli.show_source,
            },
        )?;
        print!("{listing}");
        return Ok(());
    }
    if let Some(recording_path) = cli.view_recording_path.as_ref() {
        let recording = VmRecording::load_from_file(recording_path)?;
        replay_recording_stdio(&recording);
        return Ok(());
    }

    if host_binding.is_file_runner()
        && cli.aot_load_path.is_some()
        && cli.source.is_none()
        && cli.emit_vmbc_path.is_some()
    {
        return Err(io::Error::other(
            "file runner mode does not support --emit-vmbc with standalone --aot-load",
        )
        .into());
    }

    if let Some(mut vm) =
        try_new_cli_vm_from_standalone_aot_with_services(&cli, services, host_binding)?
    {
        if let Some(output_path) = cli.emit_vmbc_path.as_ref() {
            let encoded = encode_program(vm.program())?;
            std::fs::write(output_path, &encoded)?;
            println!("wrote {} bytes to {}", encoded.len(), output_path);
            return Ok(());
        }

        run_vm_loop(&mut vm, None, cli.fuel)?;
        if cli.aot_dump {
            println!("{}", vm.dump_aot_info());
        }
        if cli.jit_dump {
            println!(
                "{}",
                vm.dump_jit_info_with_machine_code(cli.jit_dump_show_machine_code)
            );
        }
        return Ok(());
    }

    if host_binding.is_file_runner() && cli.source.is_none() {
        return Err(io::Error::other("file runner mode requires an explicit source path").into());
    }

    let source_path = resolve_source_path(cli.source.as_deref(), runtime.default_source)?;
    // Legacy and file-runner emit are compilation-only and do not require runtime adapters.
    if (services.legacy || host_binding.is_file_runner())
        && let Some(output_path) = cli.emit_vmbc_path.as_ref()
    {
        let program = load_ordinary_cli_program(&source_path, options)?;
        let encoded = encode_program(&program)?;
        std::fs::write(output_path, &encoded)?;
        println!("wrote {} bytes to {}", encoded.len(), output_path);
        return Ok(());
    }
    let mut vm = if services.source_capture_certification
        && source_path.extension().is_none_or(|ext| ext != "vmbc")
    {
        let issued = crate::compile_source_file_with_capture_certification_and_options(
            &source_path,
            options,
        )
        .map_err(|err| io::Error::other(render_source_path_error(&source_path, &err)))?;
        let mut vm = issued.into_vm().map_err(io::Error::other)?;
        vm.set_jit_config(cli_jit_config(&cli));
        configure_cli_vm(&mut vm);
        vm
    } else {
        new_cli_vm(load_ordinary_cli_program(&source_path, options)?, &cli)
    };
    let recording_program = cli.record_path.as_ref().map(|_| vm.program().clone());
    apply_runtime_flags(&mut vm, &cli)?;
    initialize_cli_vm(&mut vm, services, host_binding)?;
    if let Some(output_path) = cli.emit_vmbc_path.as_ref() {
        let encoded = encode_program(vm.program())?;
        std::fs::write(output_path, &encoded)?;
        println!("wrote {} bytes to {}", encoded.len(), output_path);
        return Ok(());
    }
    prepare_aot_for_cli(&mut vm, &cli)?;

    if let Some(record_path) = cli.record_path.as_ref() {
        let program = recording_program.expect("recording mode should clone program");
        let mut debugger = Debugger::with_recording(program);
        run_vm_loop(&mut vm, Some(&mut debugger), cli.fuel)?;
        let recording = debugger
            .take_recording()
            .ok_or_else(|| io::Error::other("recording state unavailable"))?;
        recording.save_to_file(record_path)?;
        println!(
            "recording saved to {} (frames={})",
            record_path,
            recording.frames.len()
        );
        return Ok(());
    }

    let mut debugger = if cli.debug {
        let mut debugger = if let Some(addr) = &cli.tcp_addr {
            println!("[debug] tcp debugger listening on {addr}");
            Debugger::with_tcp(addr)?
        } else {
            Debugger::new()
        };
        if cli.stop_on_entry {
            debugger.stop_on_entry();
        }
        Some(debugger)
    } else {
        None
    };

    run_vm_loop(&mut vm, debugger.as_mut(), cli.fuel)?;
    if cli.aot_dump {
        println!("{}", vm.dump_aot_info());
    }
    if cli.jit_dump {
        println!(
            "{}",
            vm.dump_jit_info_with_machine_code(cli.jit_dump_show_machine_code)
        );
    }
    Ok(())
}

fn load_ordinary_cli_program(
    source_path: &Path,
    options: CompileSourceFileOptions,
) -> Result<Program, Box<dyn std::error::Error>> {
    if source_path.extension().is_some_and(|ext| ext == "vmbc") {
        Ok(crate::decode_program(&std::fs::read(source_path)?)?)
    } else {
        let compiled = compile_source_file_with_options(source_path, options)
            .map_err(|err| io::Error::other(render_source_path_error(source_path, &err)))?;
        Ok(compiled.program.with_local_count(compiled.locals))
    }
}

#[cfg(test)]
fn try_new_cli_vm_from_standalone_aot(
    cli: &CliConfig,
    host_binding: CliHostBinding,
) -> Result<Option<Vm>, io::Error> {
    try_new_cli_vm_from_standalone_aot_with_services(cli, &CliHostServices::default(), host_binding)
}

fn try_new_cli_vm_from_standalone_aot_with_services(
    cli: &CliConfig,
    services: &CliHostServices<'_>,
    host_binding: CliHostBinding,
) -> Result<Option<Vm>, io::Error> {
    let Some(path) = cli.aot_load_path.as_deref() else {
        return Ok(None);
    };
    if cli.source.is_some() {
        return Ok(None);
    }

    let mut vm = Vm::new_from_aot_artifact_file_with_jit_config(path, cli_jit_config(cli))
        .map_err(io::Error::other)?;
    configure_cli_vm(&mut vm);
    apply_runtime_flags(&mut vm, cli)?;
    initialize_cli_vm(&mut vm, services, host_binding)?;

    if let Some(save_path) = cli.aot_save_path.as_deref() {
        vm.save_aot_artifact_to_file(save_path)
            .map_err(io::Error::other)?;
    }

    Ok(Some(vm))
}

fn apply_runtime_flags(vm: &mut Vm, cli: &CliConfig) -> Result<(), io::Error> {
    vm.set_jit_native_bridge_stats_enabled(cli.jit_dump);
    if let Some(limit) = cli.max_call_depth {
        vm.set_max_script_call_depth(limit)
            .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    }
    if let Some(interval) = cli.epoch_check_interval {
        vm.set_epoch_check_interval(interval)
            .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    }
    if let Some(fuel) = cli.fuel {
        vm.set_fuel(fuel);
    }
    if let Some(deadline) = cli.epoch_deadline {
        vm.set_epoch_deadline(deadline)
            .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    }
    Ok(())
}

fn prepare_aot_for_cli(vm: &mut Vm, cli: &CliConfig) -> Result<(), io::Error> {
    if let Some(path) = cli.aot_load_path.as_deref() {
        vm.load_aot_artifact_from_file(path)
            .map_err(io::Error::other)?;
    } else if cli.aot || cli.aot_save_path.is_some() {
        vm.compile_aot()
            .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    }

    if let Some(path) = cli.aot_save_path.as_deref() {
        vm.save_aot_artifact_to_file(path)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

fn run_vm_loop(
    vm: &mut Vm,
    mut debugger: Option<&mut Debugger>,
    fuel_recharge: Option<u64>,
) -> Result<(), io::Error> {
    loop {
        let status = if let Some(active_debugger) = debugger.as_deref_mut() {
            vm.run_with_debugger(active_debugger)
                .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?
        } else {
            vm.run()
                .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?
        };
        match status {
            VmStatus::Halted => {
                println!("vm halted");
                println!("stack: {:?}", vm.stack());
                return Ok(());
            }
            VmStatus::Yielded => match vm.last_yield_reason() {
                Some(vm::VmYieldReason::Fuel)
                    if fuel_recharge.is_some() && vm.get_fuel() == Some(0) =>
                {
                    let recharge = fuel_recharge.unwrap_or(0);
                    if recharge > 0 {
                        vm.recharge_fuel(recharge)
                            .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
                        println!("vm yielded, recharged {recharge} fuel, resuming...");
                    } else {
                        println!("vm yielded, resuming...");
                    }
                }
                Some(vm::VmYieldReason::Epoch) => {
                    let deadline = vm
                        .epoch_deadline()
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "disabled".to_string());
                    println!(
                        "vm yielded at epoch deadline (current={}, deadline={deadline})",
                        vm.current_epoch()
                    );
                    return Ok(());
                }
                _ => {
                    println!("vm yielded, resuming...");
                }
            },
            VmStatus::Waiting(_op_id) => {
                vm.wait_for_host_op_blocking()
                    .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
            }
        }
    }
}

fn render_source_path_error(source_path: &Path, err: &SourcePathError) -> String {
    match err {
        SourcePathError::SourceWithMap { .. } => {
            vm::render_source_path_error(source_path, err, true)
        }
        SourcePathError::Source(error) => render_source_error_at_path(source_path, None, error),
        SourcePathError::InvalidImportSyntax {
            path,
            line,
            message,
        } => {
            let source = std::fs::read_to_string(path).unwrap_or_default();
            let mut source_map = SourceMap::new();
            let source_id = source_map.add_source(path.display().to_string(), source);
            let parse = vm::ParseError::at_line(*line, message.clone())
                .with_line_span_from_source(&source_map, source_id);
            render_source_error(&source_map, &parse, true)
        }
        _ => err.to_string(),
    }
}

fn render_source_error_at_path(
    source_path: &Path,
    source_override: Option<&str>,
    error: &vm::SourceError,
) -> String {
    match error {
        vm::SourceError::Parse(parse) => {
            let render_path = parse
                .message
                .split_once(": ")
                .map(|(path, _)| Path::new(path))
                .filter(|path| path.exists())
                .unwrap_or(source_path);
            let source = source_override
                .filter(|_| render_path == source_path)
                .map(str::to_owned)
                .unwrap_or_else(|| std::fs::read_to_string(render_path).unwrap_or_default());
            let mut source_map = SourceMap::new();
            let source_id = source_map.add_source(render_path.display().to_string(), source);
            let parse = parse
                .clone()
                .with_line_span_from_source(&source_map, source_id);
            render_source_error(&source_map, &parse, true)
        }
        vm::SourceError::Compile(compile) => {
            let render_path = compile
                .source_name()
                .map(Path::new)
                .filter(|path| path.exists())
                .unwrap_or(source_path);
            let source = std::fs::read_to_string(render_path).unwrap_or_default();
            let mut source_map = SourceMap::new();
            source_map.add_source(render_path.display().to_string(), source);
            vm::render_compile_error(&source_map, compile, true)
        }
    }
}

fn render_format_path_error(source_path: &Path, source: &str, err: &vm::FormatError) -> String {
    match err {
        vm::FormatError::Parse(parse) => {
            let mut source_map = SourceMap::new();
            let source_id =
                source_map.add_source(source_path.display().to_string(), source.to_string());
            let parse = parse
                .clone()
                .with_line_span_from_source(&source_map, source_id);
            render_source_error(&source_map, &parse, true)
        }
        vm::FormatError::UnsupportedFlavor(_) => err.to_string(),
    }
}

fn run_fmt(
    cli: &CliConfig,
    runtime: &CliRuntime,
    options: &CompileSourceFileOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let source_arg = cli
        .source
        .as_deref()
        .ok_or_else(|| io::Error::other("fmt mode requires a source path"))?;
    let source_path = resolve_source_path(Some(source_arg), runtime.default_source)?;
    let flavor = source_flavor_from_path(&source_path)?;
    let source = std::fs::read_to_string(&source_path)?;
    let formatted = format_source_with_flavor_and_options(&source, flavor, options)
        .map_err(|err| io::Error::other(render_format_path_error(&source_path, &source, &err)))?;

    if cli.fmt_check {
        if formatted == source {
            return Ok(());
        }
        return Err(Box::new(io::Error::other(format!(
            "would reformat {}",
            source_path.display()
        ))));
    }

    if formatted == source {
        println!("already formatted {}", source_path.display());
        return Ok(());
    }

    std::fs::write(&source_path, formatted)?;
    println!("formatted {}", source_path.display());
    Ok(())
}

fn parse_cli_args(args: &[String]) -> Result<CliConfig, String> {
    let mut cfg = CliConfig::default();
    if args.is_empty() {
        cfg.repl = true;
        return Ok(cfg);
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-V" | "--version"))
    {
        cfg.version = true;
        return Ok(cfg);
    }
    let mut index = 0usize;

    if let Some(first) = args.first()
        && first == "debug"
    {
        cfg.debug = true;
        index = 1;
    } else if let Some(first) = args.first()
        && first == "repl"
    {
        cfg.repl = true;
        index = 1;
    } else if let Some(first) = args.first()
        && first == "fmt"
    {
        cfg.fmt = true;
        index = 1;
    }

    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => {
                cfg.help = true;
                index += 1;
            }
            "--debug" => {
                cfg.debug = true;
                index += 1;
            }
            "--tcp" => {
                cfg.debug = true;
                let addr = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --tcp".to_string())?
                    .clone();
                cfg.tcp_addr = Some(addr);
                index += 2;
            }
            "--stop-on-entry" => {
                cfg.debug = true;
                cfg.stop_on_entry = true;
                index += 1;
            }
            "--no-stop-on-entry" => {
                cfg.debug = true;
                cfg.stop_on_entry = false;
                index += 1;
            }
            "--aot" => {
                cfg.aot = true;
                index += 1;
            }
            "--aot-dump" => {
                cfg.aot_dump = true;
                index += 1;
            }
            "--aot-save" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --aot-save".to_string())?;
                cfg.aot_save_path = Some(path.clone());
                index += 2;
            }
            "--aot-load" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --aot-load".to_string())?;
                cfg.aot_load_path = Some(path.clone());
                index += 2;
            }
            "--jit-dump" | "--dump-jit" => {
                cfg.jit_dump = true;
                index += 1;
            }
            "--jit-dump-no-code" => {
                cfg.jit_dump_show_machine_code = false;
                index += 1;
            }
            "--jit-hot-loop" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --jit-hot-loop".to_string())?;
                let value = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --jit-hot-loop value '{raw}'"))?;
                cfg.jit_hot_loop_threshold = Some(value);
                index += 2;
            }
            "--fuel" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --fuel".to_string())?;
                let value = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --fuel value '{raw}'"))?;
                cfg.fuel = Some(value);
                index += 2;
            }
            "--max-call-depth" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --max-call-depth".to_string())?;
                let value = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-call-depth value '{raw}'"))?;
                if value == 0 {
                    return Err("--max-call-depth must be greater than zero".to_string());
                }
                cfg.max_call_depth = Some(value);
                index += 2;
            }
            value if value.starts_with("--max-call-depth=") => {
                let raw = value.trim_start_matches("--max-call-depth=");
                let value = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --max-call-depth value '{raw}'"))?;
                if value == 0 {
                    return Err("--max-call-depth must be greater than zero".to_string());
                }
                cfg.max_call_depth = Some(value);
                index += 1;
            }
            "--epoch-deadline" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --epoch-deadline".to_string())?;
                let value = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --epoch-deadline value '{raw}'"))?;
                cfg.epoch_deadline = Some(value);
                index += 2;
            }
            "--emit-vmbc" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --emit-vmbc".to_string())?;
                cfg.emit_vmbc_path = Some(path.clone());
                index += 2;
            }
            "--epoch-check-interval" => {
                let raw = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --epoch-check-interval".to_string())?;
                cfg.epoch_check_interval = Some(parse_cli_u32_flag("--epoch-check-interval", raw)?);
                index += 2;
            }
            "--disasm-vmbc" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --disasm-vmbc".to_string())?;
                cfg.disasm_vmbc_path = Some(path.clone());
                index += 2;
            }
            value if value.starts_with("--epoch-check-interval=") => {
                let raw = value.trim_start_matches("--epoch-check-interval=");
                cfg.epoch_check_interval = Some(parse_cli_u32_flag("--epoch-check-interval", raw)?);
                index += 1;
            }
            "--record" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --record".to_string())?;
                cfg.record_path = Some(path.clone());
                index += 2;
            }
            "--view-record" => {
                let path = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --view-record".to_string())?;
                cfg.view_recording_path = Some(path.clone());
                index += 2;
            }
            "--show-source" => {
                cfg.show_source = true;
                index += 1;
            }
            "--check" => {
                cfg.fmt_check = true;
                index += 1;
            }
            "--repl" => {
                cfg.repl = true;
                index += 1;
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown flag '{value}'"));
            }
            path => {
                if cfg.source.is_some() {
                    return Err("multiple source paths provided".to_string());
                }
                cfg.source = Some(path.to_string());
                index += 1;
            }
        }
    }

    if !cfg.jit_dump_show_machine_code && !cfg.jit_dump {
        return Err("--jit-dump-no-code requires --jit-dump or --dump-jit".to_string());
    }
    if cfg.fmt_check && !cfg.fmt {
        return Err("--check requires fmt mode".to_string());
    }
    if cfg.fuel.is_some() && cfg.epoch_deadline.is_some() {
        return Err("--fuel and --epoch-deadline are mutually exclusive".to_string());
    }
    if cfg.fuel.is_some() && cfg.epoch_check_interval.is_some() {
        return Err("--fuel cannot be combined with --epoch-check-interval".to_string());
    }
    if cfg.aot && cfg.aot_load_path.is_some() {
        return Err("--aot and --aot-load are mutually exclusive".to_string());
    }

    if cfg.repl {
        if cfg.source.is_some() {
            return Err("repl mode does not accept a source path".to_string());
        }
        if cfg.debug
            || cfg.aot
            || cfg.aot_dump
            || cfg.aot_save_path.is_some()
            || cfg.aot_load_path.is_some()
            || cfg.tcp_addr.is_some()
            || cfg.jit_dump
            || cfg.jit_hot_loop_threshold.is_some()
            || cfg.max_call_depth.is_some()
            || cfg.fuel.is_some()
            || cfg.epoch_deadline.is_some()
            || cfg.epoch_check_interval.is_some()
            || cfg.emit_vmbc_path.is_some()
            || cfg.disasm_vmbc_path.is_some()
            || cfg.record_path.is_some()
            || cfg.view_recording_path.is_some()
        {
            return Err(
                "repl mode cannot be combined with debug/aot/jit/fuel/epoch/emit/disasm runtime flags"
                    .to_string(),
            );
        }
    }
    if cfg.disasm_vmbc_path.is_some() {
        if cfg.source.is_some() {
            return Err("disasm mode does not accept a source path".to_string());
        }
        if cfg.repl
            || cfg.debug
            || cfg.aot
            || cfg.aot_dump
            || cfg.aot_save_path.is_some()
            || cfg.aot_load_path.is_some()
            || cfg.tcp_addr.is_some()
            || cfg.jit_dump
            || cfg.jit_hot_loop_threshold.is_some()
            || cfg.max_call_depth.is_some()
            || cfg.fuel.is_some()
            || cfg.epoch_deadline.is_some()
            || cfg.epoch_check_interval.is_some()
            || cfg.emit_vmbc_path.is_some()
            || cfg.record_path.is_some()
            || cfg.view_recording_path.is_some()
        {
            return Err(
                "disasm mode cannot be combined with repl/debug/aot/jit/fuel/epoch/emit runtime flags"
                    .to_string(),
            );
        }
    } else if cfg.show_source {
        return Err("--show-source requires --disasm-vmbc".to_string());
    }

    if cfg.fmt {
        if cfg.source.is_none() && !cfg.help {
            return Err("fmt mode requires a source path".to_string());
        }
        if cfg.repl
            || cfg.debug
            || cfg.aot
            || cfg.aot_dump
            || cfg.aot_save_path.is_some()
            || cfg.aot_load_path.is_some()
            || cfg.tcp_addr.is_some()
            || cfg.jit_dump
            || cfg.jit_hot_loop_threshold.is_some()
            || cfg.max_call_depth.is_some()
            || cfg.fuel.is_some()
            || cfg.epoch_deadline.is_some()
            || cfg.epoch_check_interval.is_some()
            || cfg.emit_vmbc_path.is_some()
            || cfg.disasm_vmbc_path.is_some()
            || cfg.record_path.is_some()
            || cfg.view_recording_path.is_some()
            || cfg.show_source
        {
            return Err(
                "fmt mode cannot be combined with repl/debug/aot/jit/fuel/epoch/emit/disasm/record flags"
                    .to_string(),
            );
        }
    }

    if cfg.debug
        && (cfg.aot || cfg.aot_dump || cfg.aot_save_path.is_some() || cfg.aot_load_path.is_some())
    {
        return Err("debug mode cannot be combined with aot runtime flags".to_string());
    }

    if cfg.epoch_check_interval.is_some() && cfg.epoch_deadline.is_none() && !cfg.debug {
        return Err("--epoch-check-interval requires --epoch-deadline or --debug".to_string());
    }
    if cfg.record_path.is_some()
        && (cfg.debug
            || cfg.aot
            || cfg.aot_dump
            || cfg.aot_save_path.is_some()
            || cfg.aot_load_path.is_some()
            || cfg.tcp_addr.is_some()
            || cfg.jit_dump
            || cfg.jit_hot_loop_threshold.is_some()
            || cfg.emit_vmbc_path.is_some()
            || cfg.disasm_vmbc_path.is_some()
            || cfg.view_recording_path.is_some()
            || cfg.show_source)
    {
        return Err(
            "record mode cannot be combined with debug/aot/jit/emit/disasm/view-record flags"
                .to_string(),
        );
    }
    if cfg.view_recording_path.is_some()
        && (cfg.source.is_some()
            || cfg.debug
            || cfg.aot
            || cfg.aot_dump
            || cfg.aot_save_path.is_some()
            || cfg.aot_load_path.is_some()
            || cfg.tcp_addr.is_some()
            || cfg.jit_dump
            || cfg.jit_hot_loop_threshold.is_some()
            || cfg.max_call_depth.is_some()
            || cfg.fuel.is_some()
            || cfg.epoch_deadline.is_some()
            || cfg.epoch_check_interval.is_some()
            || cfg.emit_vmbc_path.is_some()
            || cfg.disasm_vmbc_path.is_some()
            || cfg.record_path.is_some()
            || cfg.show_source)
    {
        return Err(
            "view-record mode cannot be combined with source/debug/aot/jit/fuel/epoch/emit/disasm flags"
                .to_string(),
        );
    }

    Ok(cfg)
}

fn resolve_source_path(arg: Option<&str>, default_source: &str) -> Result<PathBuf, io::Error> {
    let rel = arg.unwrap_or(default_source);
    let provided = PathBuf::from(rel);
    if provided.is_absolute() {
        return Ok(provided);
    }

    let cwd_path = std::env::current_dir()?.join(&provided);
    if cwd_path.exists() {
        return Ok(cwd_path);
    }

    Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join(provided))
}

fn source_flavor_from_path(path: &Path) -> Result<SourceFlavor, io::Error> {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .ok_or_else(|| io::Error::other(SourcePathError::MissingExtension))?;
    SourceFlavor::from_extension(ext)
        .ok_or_else(|| io::Error::other(SourcePathError::UnsupportedExtension(ext.to_string())))
}

fn parse_cli_u32_flag(flag: &str, raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("invalid {flag} value '{raw}'"))
}

fn register_imports(vm: &mut Vm, imports: &[HostImport]) -> Result<(), io::Error> {
    for import in imports {
        if import.name.starts_with("http::") {
            return Err(io::Error::other(format!(
                "host function '{}' requires pd-edge runtime context",
                import.name,
            )));
        }
    }
    if imports.is_empty() {
        return Ok(());
    }
    let plan = cli_host_registry()
        .prepare_shared_plan(imports)
        .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    cli_host_registry()
        .bind_vm_with_plan(vm, &plan)
        .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    Ok(())
}

fn initialize_cli_vm(
    vm: &mut Vm,
    services: &CliHostServices<'_>,
    host_binding: CliHostBinding,
) -> Result<(), io::Error> {
    match host_binding {
        CliHostBinding::Legacy => services.initialize_vm(vm),
        CliHostBinding::FileRunner(register) => {
            let imports = vm.program().imports.clone();
            bind_file_runner_imports(vm, &imports, register)
        }
    }
}

fn bind_file_runner_imports(
    vm: &mut Vm,
    imports: &[HostImport],
    register: fn(&mut HostFunctionRegistry) -> vm::VmResult<()>,
) -> Result<(), io::Error> {
    for import in imports {
        if import.name.starts_with("http::") {
            return Err(io::Error::other(format!(
                "host function '{}' requires pd-edge runtime context",
                import.name,
            )));
        }
    }
    if imports.is_empty() {
        return Ok(());
    }

    let mut registry = HostFunctionRegistry::new();
    registry.register_static("add_one", 1, add_one_host_function);
    registry.register_static("echo", 1, echo_host_function);
    register(&mut registry).map_err(|err| io::Error::other(err.to_string()))?;

    let schemas = vm.program().host_import_schemas().to_vec();
    let plan = registry
        .prepare_shared_plan_with_schemas(imports, &schemas)
        .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    registry
        .bind_vm_with_plan(vm, &plan)
        .map_err(|err| io::Error::other(render_vm_error(vm, &err)))?;
    Ok(())
}

fn new_cli_vm(program: Program, cli: &CliConfig) -> Vm {
    let mut vm = Vm::new_with_jit_config(program, cli_jit_config(cli));
    configure_cli_vm(&mut vm);
    vm
}

fn cli_jit_config(cli: &CliConfig) -> JitConfig {
    let mut jit_config = JitConfig::default();
    if let Some(hot_loop_threshold) = cli.jit_hot_loop_threshold {
        jit_config.hot_loop_threshold = hot_loop_threshold;
    }
    jit_config
}

fn configure_cli_vm(vm: &mut Vm) {
    vm.set_runtime_print_sink(|rendered| {
        print!("{rendered}");
    });
}

fn cli_host_registry() -> &'static HostFunctionRegistry {
    static REGISTRY: OnceLock<HostFunctionRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = HostFunctionRegistry::new();
        registry.register_static("add_one", 1, add_one_host_function);
        registry.register_static("echo", 1, echo_host_function);
        registry
    })
}

fn print_usage(binary_name: &str, file_runner: bool) {
    print!("{}", usage_text(binary_name, file_runner));
}

fn usage_text(binary_name: &str, file_runner: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!("features: {}\n\n", cli_build_feature_summary()));
    out.push_str("Usage:\n");
    if file_runner {
        out.push_str(&format!("  {binary_name} <source_path>\n"));
        out.push_str(&format!("  {binary_name} --version\n"));
        out.push_str(&format!("  {binary_name} fmt [--check] <source_path>\n"));
        out.push_str(&format!(
            "  {binary_name} --emit-vmbc <output.vmbc> <source_path>\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --disasm-vmbc <input.vmbc> [--show-source]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --record <output.pdr> <source_path>\n"
        ));
        out.push_str(&format!("  {binary_name} --view-record <input.pdr>\n"));
        out.push_str(&format!(
            "  {binary_name} --debug [--stop-on-entry|--no-stop-on-entry] <source_path>\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --debug --tcp <addr> <source_path>\n"
        ));
        out.push_str(&format!("  {binary_name} --aot-load <artifact.pat>\n"));
        out.push_str(&format!(
            "  {binary_name} [--aot|--aot-save <artifact.pat>] [--aot-dump] <source_path>\n"
        ));
        out.push_str(&format!(
            "  {binary_name} [--jit-hot-loop <n>] [--jit-dump|--dump-jit] [--jit-dump-no-code] [--emit-vmbc <output.vmbc>] <source_path>\n"
        ));
        out.push_str(&format!(
            "  {binary_name} [--max-call-depth <n>] [--fuel <n>|--epoch-deadline <n>] [--epoch-check-interval <n>] <source_path>\n"
        ));
        out.push_str(&format!(
            "  {binary_name} debug [--tcp <addr>] <source_path>\n"
        ));
    } else {
        out.push_str(&format!(
            "  {binary_name}                  (defaults to REPL)\n"
        ));
        out.push_str(&format!("  {binary_name} --version\n"));
        out.push_str(&format!("  {binary_name} [source_path]\n"));
        out.push_str(&format!("  {binary_name} fmt [--check] <source_path>\n"));
        out.push_str(&format!("  {binary_name} --repl\n"));
        out.push_str(&format!("  {binary_name} repl\n"));
        out.push_str(&format!(
            "  {binary_name} --emit-vmbc <output.vmbc> [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --disasm-vmbc <input.vmbc> [--show-source]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --record <output.pdr> [source_path]\n"
        ));
        out.push_str(&format!("  {binary_name} --view-record <input.pdr>\n"));
        out.push_str(&format!(
            "  {binary_name} --debug [--stop-on-entry|--no-stop-on-entry] [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} --debug --tcp <addr> [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} [--aot|--aot-load <artifact.pat>] [--aot-save <artifact.pat>] [--aot-dump] [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} [--jit-hot-loop <n>] [--jit-dump|--dump-jit] [--jit-dump-no-code] [--emit-vmbc <output.vmbc>] [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} [--max-call-depth <n>] [--fuel <n>|--epoch-deadline <n>] [--epoch-check-interval <n>] [source_path]\n"
        ));
        out.push_str(&format!(
            "  {binary_name} debug [--tcp <addr>] [source_path]\n"
        ));
    }
    out.push('\n');
    out.push_str("Options:\n");
    out.push_str("  -V, --version              Show version with git metadata\n");
    out.push_str("  -h, --help                 Show this help\n");
    out.push_str(
        "      --check                In fmt mode, fail if formatting would change the file\n",
    );
    out.push_str(
        "      --max-call-depth <n>   Set the positive script call-frame limit (default: 1024)\n",
    );
    if file_runner {
        out.push_str(
            "      --emit-vmbc <path>     Write VMBC; cannot be combined with standalone --aot-load\n",
        );
    }
    out
}

fn cli_build_features() -> Vec<String> {
    let mut features = Vec::new();
    if cfg!(feature = "cranelift-jit") {
        features.push("cranelift-jit".to_string());
    }
    if cfg!(feature = "runtime") {
        features.push("runtime".to_string());
    }
    if CompileSourceFileOptions::default()
        .module_override_source("stdlib/rss/strings.rss")
        .is_some()
    {
        features.push("stdlibs".to_string());
    }
    let modules = builtin_namespace_specs()
        .iter()
        .map(|spec| spec.namespace)
        .collect::<Vec<_>>()
        .join(", ");
    features.push(format!("modules={modules}"));
    features
}

fn cli_build_feature_summary() -> String {
    cli_build_features().join(", ")
}

fn binary_version_text(binary: &str) -> String {
    let git_tag = option_env!("PD_BUILD_GIT_TAG").unwrap_or("untagged");
    let git_commit = option_env!("PD_BUILD_GIT_COMMIT").unwrap_or("unknown");
    let git_dirty = option_env!("PD_BUILD_GIT_DIRTY").unwrap_or("false");
    let dirty = matches!(git_dirty, "true" | "1" | "yes" | "dirty");

    if dirty {
        format!("{binary} {git_tag} (dirty commit: {git_commit})")
    } else {
        format!("{binary} {git_tag}")
    }
}

/// Run the supported RustScript REPL with caller options and per-VM host services.
/// Guest callable locals retain the existing program-replacement invalidation rule.
pub fn run_repl_with_options(
    options: CompileSourceFileOptions,
    services: &CliHostServices<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let options = services.compile_options(options)?;
    println!("pd-vm REPL (RustScript)");
    println!("features: {}", cli_build_feature_summary());
    println!("history: up/down arrows, commands: .help, .quit, .cancel");
    let mut editor = DefaultEditor::new()?;
    let mut session = ReplSession::default();
    let mut active_store: Option<vm::Store<()>> = None;
    let mut pending_input = String::new();
    loop {
        let prompt = if pending_input.is_empty() {
            "pd-vm> "
        } else {
            "...> "
        };
        match editor.readline(prompt) {
            Ok(line) => {
                let trimmed = line.trim();
                if pending_input.is_empty() {
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(action) = handle_repl_command(trimmed) {
                        if action == ReplAction::Break {
                            break;
                        }
                        continue;
                    }
                } else if trimmed == ".cancel" {
                    pending_input.clear();
                    println!("pending input cleared");
                    continue;
                }

                if !pending_input.is_empty() {
                    pending_input.push('\n');
                }
                pending_input.push_str(line.trim_end());
                if !is_repl_input_complete(&pending_input) {
                    continue;
                }

                let snippet = pending_input.trim().to_string();
                pending_input.clear();
                if snippet.is_empty() {
                    continue;
                }

                let _ = editor.add_history_entry(&snippet);
                let compiled =
                    match compile_repl_snippet_with_options(&snippet, &session.locals, &options) {
                        Ok(compiled) => compiled,
                        Err(err) => {
                            println!("{}", render_repl_compile_error(&snippet, &err));
                            continue;
                        }
                    };
                let moved_by_rebinding =
                    repl_locals_moved_by_rebinding(&compiled.compiled.program, &session.locals);
                let no_repl_moves = BTreeSet::new();
                let mut vm = Vm::new_with_jit_config(
                    compiled
                        .compiled
                        .program
                        .with_local_count(compiled.compiled.locals),
                    JitConfig::default(),
                );
                configure_cli_vm(&mut vm);
                if let Err(err) = services.initialize_vm(&mut vm) {
                    println!("{err}");
                    continue;
                }
                if let Err(err) = seed_repl_vm_locals(&mut vm, &session.locals) {
                    println!("{}", render_vm_error(&vm, &err));
                    continue;
                }
                if let Some(store) = active_store.as_mut() {
                    store.replace_vm(vm);
                } else {
                    active_store = Some(vm::Store::from_vm(vm));
                }
                let vm = active_store
                    .as_mut()
                    .expect("REPL store must be installed")
                    .vm_mut();
                loop {
                    match vm.run() {
                        Ok(VmStatus::Halted) => {
                            sync_repl_session(
                                vm,
                                &compiled.bindings,
                                &moved_by_rebinding,
                                &mut session,
                            );
                            if let Some(value) = vm.stack().last() {
                                println!(
                                    "=> {}",
                                    format_repl_result(value, compiled.result_schema.as_ref())
                                );
                            } else {
                                println!("=> <empty>");
                            }
                            break;
                        }
                        Ok(VmStatus::Yielded) => continue,
                        Ok(VmStatus::Waiting(_op_id)) => {
                            if let Err(err) = vm.wait_for_host_op_blocking() {
                                sync_repl_session(
                                    vm,
                                    &compiled.bindings,
                                    &no_repl_moves,
                                    &mut session,
                                );
                                println!("{}", render_vm_error(vm, &err));
                                break;
                            }
                            continue;
                        }
                        Err(err) => {
                            sync_repl_session(vm, &compiled.bindings, &no_repl_moves, &mut session);
                            println!("{}", render_vm_error(vm, &err));
                            break;
                        }
                    }
                }
            }
            Err(ReadlineError::Interrupted) => {
                if pending_input.is_empty() {
                    println!("bye");
                    break;
                }
                pending_input.clear();
                println!("pending input cleared");
            }
            Err(ReadlineError::Eof) => {
                println!("bye");
                break;
            }
            Err(err) => {
                return Err(Box::new(io::Error::other(err.to_string())));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct ReplSession {
    locals: BTreeMap<String, ReplSessionLocal>,
}

#[derive(Clone, Debug, PartialEq)]
struct ReplSessionLocal {
    value: Value,
    mutable: bool,
    schema: Option<crate::compiler::TypeSchema>,
    optional: bool,
    moved: bool,
}

fn repl_locals_moved_by_rebinding(
    program: &Program,
    locals: &BTreeMap<String, ReplSessionLocal>,
) -> BTreeSet<String> {
    let Some(debug) = program.debug.as_ref() else {
        return BTreeSet::new();
    };
    let persisted_by_slot = locals
        .keys()
        .filter_map(|name| debug.local_index(name).map(|slot| (slot, name.clone())))
        .collect::<BTreeMap<_, _>>();
    let mut moved = BTreeSet::new();
    let mut move_store_offsets = BTreeSet::new();
    let mut ip = 0;

    while ip < program.code.len() {
        let Ok(opcode) = OpCode::try_from(program.code[ip]) else {
            break;
        };
        if opcode == OpCode::Ldloc
            && let Some(source) = program.code.get(ip + 1).copied()
            && let Some(name) = persisted_by_slot.get(&source)
        {
            let direct_target = program
                .code
                .get(ip + 2)
                .copied()
                .and_then(|byte| OpCode::try_from(byte).ok())
                .filter(|opcode| *opcode == OpCode::Stloc)
                .and_then(|_| program.code.get(ip + 3).copied());
            if direct_target.is_some_and(|target| target != source) {
                moved.insert(name.clone());
            }
            let null_store = program
                .code
                .get(ip + 2)
                .copied()
                .and_then(|byte| OpCode::try_from(byte).ok())
                .filter(|opcode| *opcode == OpCode::Ldc)
                .and_then(|_| program.code.get(ip + 3..ip + 7))
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_le_bytes)
                .and_then(|index| program.constants.get(index as usize))
                .is_some_and(|value| value == &Value::Null)
                && program.code.get(ip + 7).copied() == Some(OpCode::Stloc as u8)
                && program.code.get(ip + 8).copied() == Some(source);
            let detach_local = program
                .code
                .get(ip + 2)
                .copied()
                .and_then(|byte| OpCode::try_from(byte).ok())
                .filter(|opcode| *opcode == OpCode::Ldc)
                .and_then(|_| program.code.get(ip + 3..ip + 7))
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_le_bytes)
                .and_then(|index| program.constants.get(index as usize))
                .is_some_and(|value| value == &Value::Int(i64::from(source)))
                && program.code.get(ip + 7).copied() == Some(OpCode::Call as u8)
                && program
                    .code
                    .get(ip + 8..ip + 10)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u16::from_le_bytes)
                    == Some(crate::builtins::BuiltinFunction::DetachLocal.call_index())
                && program.code.get(ip + 10).copied() == Some(1);
            if null_store || detach_local {
                moved.insert(name.clone());
            }
            if null_store {
                move_store_offsets.insert(ip + 7);
            }
        }
        if opcode == OpCode::Stloc
            && !move_store_offsets.contains(&ip)
            && let Some(target) = program.code.get(ip + 1).copied()
            && let Some(name) = persisted_by_slot.get(&target)
        {
            moved.remove(name);
        }
        ip += 1 + opcode.operand_len();
    }
    moved
}

fn repl_value_contains_callable(value: &Value) -> bool {
    match value {
        Value::Callable(_) => true,
        Value::Array(values) => values.iter().any(repl_value_contains_callable),
        Value::Map(values) => values.iter().any(|(key, value)| {
            repl_value_contains_callable(key) || repl_value_contains_callable(value)
        }),
        _ => false,
    }
}

fn sync_repl_session(
    vm: &Vm,
    bindings: &[ReplLocalBinding],
    moved_by_rebinding: &BTreeSet<String>,
    session: &mut ReplSession,
) {
    if bindings.is_empty() {
        session.locals.clear();
        return;
    }
    let Some(debug) = vm.debug_info() else {
        session.locals.clear();
        return;
    };
    let mut next = BTreeMap::new();
    for binding in bindings {
        let Some(index) = debug.local_index(&binding.name) else {
            continue;
        };
        let Some(value) = vm.locals().get(index as usize) else {
            continue;
        };
        if repl_value_contains_callable(value) {
            continue;
        }
        let (schema, optional) = if binding.schema.is_some() {
            (binding.schema.clone(), binding.optional)
        } else {
            // Legacy callers can supply bindings without checked schema facts.
            let (schema, optional) = repl_local_schema_from_vm(vm, index as usize, value);
            (schema, optional || binding.optional)
        };
        let moved = moved_by_rebinding.contains(&binding.name)
            || (!optional
                && value == &Value::Null
                && matches!(
                    schema,
                    Some(vm::compiler::TypeSchema::String | vm::compiler::TypeSchema::Bytes)
                ));
        next.insert(
            binding.name.clone(),
            ReplSessionLocal {
                value: value.clone(),
                mutable: binding.mutable,
                schema,
                optional,
                moved,
            },
        );
    }
    session.locals = next;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplAction {
    Continue,
    Break,
}

fn handle_repl_command(line: &str) -> Option<ReplAction> {
    match line {
        ".quit" | ".exit" => Some(ReplAction::Break),
        ".cancel" => {
            println!("no pending input");
            Some(ReplAction::Continue)
        }
        ".help" => {
            println!("commands:");
            println!("  .help      show commands");
            println!("  .quit      quit repl");
            println!("  .exit      quit repl");
            println!("  .cancel    clear pending multiline input");
            Some(ReplAction::Continue)
        }
        _ if line.starts_with('.') => {
            println!("unknown command: {line}");
            Some(ReplAction::Continue)
        }
        _ => None,
    }
}

#[cfg(test)]
fn compile_repl_snippet(
    input: &str,
    locals: &BTreeMap<String, ReplSessionLocal>,
) -> Result<vm::CompiledReplProgram, vm::SourceError> {
    compile_repl_snippet_with_options(input, locals, &CompileSourceFileOptions::default())
}

fn compile_repl_snippet_with_options(
    input: &str,
    locals: &BTreeMap<String, ReplSessionLocal>,
    options: &CompileSourceFileOptions,
) -> Result<vm::CompiledReplProgram, vm::SourceError> {
    let trimmed = input.trim_end();
    let bindings = locals
        .iter()
        .map(|(name, local)| vm::compiler::ReplLocalState {
            binding: ReplLocalBinding {
                name: name.clone(),
                mutable: local.mutable,
                schema: local.schema.clone(),
                optional: local.optional,
            },
            moved: local.moved,
        })
        .collect::<Vec<_>>();
    match vm::compiler::compile_source_for_repl_with_state_and_options(
        trimmed,
        &bindings,
        options.clone(),
    ) {
        Ok(compiled) => Ok(compiled),
        Err(first_err) => {
            if trimmed.ends_with(';') {
                return Err(first_err);
            }
            let fallback = format!("{trimmed};");
            match vm::compiler::compile_source_for_repl_with_state_and_options(
                &fallback,
                &bindings,
                options.clone(),
            ) {
                Ok(compiled) => Ok(compiled),
                Err(err @ vm::SourceError::Parse(vm::ParseError { code: Some(_), .. })) => Err(err),
                Err(err @ vm::SourceError::Compile(_)) => Err(err),
                Err(_) => Err(first_err),
            }
        }
    }
}

fn seed_repl_vm_locals(
    vm: &mut Vm,
    locals: &BTreeMap<String, ReplSessionLocal>,
) -> Result<(), VmError> {
    if locals.is_empty() {
        return Ok(());
    }
    for (name, local) in locals {
        if repl_value_contains_callable(&local.value) {
            return Err(VmError::InvalidFrameState(
                "repl callable value was invalidated by program replacement",
            ));
        }
        let index = {
            let Some(debug) = vm.debug_info() else {
                return Err(VmError::HostError(
                    "repl debug info unavailable while restoring locals".to_string(),
                ));
            };
            debug.local_index(name).ok_or_else(|| {
                VmError::HostError(format!("repl local '{name}' missing from compiled snippet"))
            })?
        };
        vm.set_local(index, local.value.clone())?;
    }
    Ok(())
}

fn repl_local_schema_from_vm(
    vm: &Vm,
    index: usize,
    value: &Value,
) -> (Option<vm::compiler::TypeSchema>, bool) {
    let fallback = repl_schema_from_value(value);
    let Some(type_map) = vm.program().type_map.as_ref() else {
        return (fallback, false);
    };
    let schema = type_map
        .local_schemas
        .get(index)
        .cloned()
        .flatten()
        .or_else(|| {
            type_map
                .local_types
                .get(index)
                .copied()
                .and_then(repl_schema_from_value_type)
        })
        .or(fallback);
    let optional = type_map.optional_slots.get(index).copied().unwrap_or(false);
    (schema, optional)
}

fn repl_schema_from_value(value: &Value) -> Option<vm::compiler::TypeSchema> {
    use vm::compiler::TypeSchema;

    match value {
        Value::Null => Some(TypeSchema::Null),
        Value::Int(_) => Some(TypeSchema::Int),
        Value::Float(_) => Some(TypeSchema::Float),
        Value::Bool(_) => Some(TypeSchema::Bool),
        Value::String(_) => Some(TypeSchema::String),
        Value::Bytes(_) => Some(TypeSchema::Bytes),
        Value::Array(_) => Some(TypeSchema::Array(Box::new(TypeSchema::Unknown))),
        Value::Map(_) => Some(TypeSchema::Map(Box::new(TypeSchema::Unknown))),
        Value::Callable(_) => Some(TypeSchema::Callable {
            params: Vec::new(),
            result: Box::new(TypeSchema::Unknown),
        }),
    }
}

fn repl_schema_from_value_type(value_type: vm::ValueType) -> Option<vm::compiler::TypeSchema> {
    use vm::compiler::TypeSchema;

    match value_type {
        vm::ValueType::Unknown => None,
        vm::ValueType::Null => Some(TypeSchema::Null),
        vm::ValueType::Int => Some(TypeSchema::Int),
        vm::ValueType::Float => Some(TypeSchema::Float),
        vm::ValueType::Bool => Some(TypeSchema::Bool),
        vm::ValueType::String => Some(TypeSchema::String),
        vm::ValueType::Bytes => Some(TypeSchema::Bytes),
        vm::ValueType::Array => Some(TypeSchema::Array(Box::new(TypeSchema::Unknown))),
        vm::ValueType::Map => Some(TypeSchema::Map(Box::new(TypeSchema::Unknown))),
        vm::ValueType::Callable => Some(TypeSchema::Callable {
            params: Vec::new(),
            result: Box::new(TypeSchema::Unknown),
        }),
    }
}

fn is_repl_input_complete(input: &str) -> bool {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Delimiter {
        Paren,
        Bracket,
        Brace,
    }

    let mut stack: Vec<Delimiter> = Vec::new();
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut code = String::with_capacity(input.len());

    while let Some(ch) = chars.next() {
        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
                code.push('\n');
            }
            continue;
        }
        if in_block_comment {
            if ch == '*'
                && let Some('/') = chars.peek()
            {
                chars.next();
                in_block_comment = false;
            }
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => {
                    in_string = false;
                    code.push('"');
                }
                _ => {}
            }
            continue;
        }

        if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    in_line_comment = true;
                    continue;
                }
                Some('*') => {
                    chars.next();
                    in_block_comment = true;
                    continue;
                }
                _ => {}
            }
        }

        match ch {
            '"' => {
                in_string = true;
                code.push('"');
            }
            '(' => {
                stack.push(Delimiter::Paren);
                code.push(ch);
            }
            '[' => {
                stack.push(Delimiter::Bracket);
                code.push(ch);
            }
            '{' => {
                stack.push(Delimiter::Brace);
                code.push(ch);
            }
            ')' => {
                if stack.pop() != Some(Delimiter::Paren) {
                    return true;
                }
                code.push(ch);
            }
            ']' => {
                if stack.pop() != Some(Delimiter::Bracket) {
                    return true;
                }
                code.push(ch);
            }
            '}' => {
                if stack.pop() != Some(Delimiter::Brace) {
                    return true;
                }
                code.push(ch);
            }
            _ => code.push(ch),
        }
    }

    if in_string || in_block_comment || !stack.is_empty() {
        return false;
    }

    let trimmed = code.trim_end();
    if trimmed.is_empty() {
        return true;
    }

    const TRAILING_INCOMPLETE_TOKENS: [&str; 18] = [
        "=>", "::", "&&", "||", "<=", ">=", "==", "!=", "=", ",", ".", "+", "-", "*", "/", "%",
        "!", ":",
    ];
    !TRAILING_INCOMPLETE_TOKENS
        .iter()
        .any(|token| trimmed.ends_with(token))
}

fn render_repl_compile_error(snippet: &str, err: &vm::SourceError) -> String {
    match err {
        vm::SourceError::Parse(parse) => {
            let mut source_map = SourceMap::new();
            let source_id = source_map.add_source("<repl>", snippet.to_string());
            let parse = parse
                .clone()
                .with_line_span_from_source(&source_map, source_id);
            render_source_error(&source_map, &parse, true)
        }
        _ => err.to_string(),
    }
}

fn add_one_host_function(_vm: &mut Vm, args: &[Value]) -> Result<CallOutcome, VmError> {
    let value = match args.first() {
        Some(Value::Int(value)) => *value,
        _ => return Err(VmError::TypeMismatch("int")),
    };
    Ok(CallOutcome::Return(CallReturn::one(Value::Int(value + 1))))
}

fn echo_host_function(_vm: &mut Vm, args: &[Value]) -> Result<CallOutcome, VmError> {
    let value = args.first().cloned().ok_or(VmError::StackUnderflow)?;
    Ok(CallOutcome::Return(CallReturn::one(value)))
}

fn format_repl_result(value: &Value, result_schema: Option<&crate::TypeSchema>) -> String {
    match result_schema {
        Some(schema) => format_logical_value(value, schema),
        None => format_value(value),
    }
}

fn format_logical_value(value: &Value, schema: &crate::TypeSchema) -> String {
    match schema {
        crate::TypeSchema::Option(inner) => match crate::option::payload(value) {
            Ok((false, _)) => "None".to_string(),
            Ok((true, Some(payload))) => {
                format!("Some({})", format_logical_value(payload, inner))
            }
            // A canonical host writer may omit the Null-valued Unit payload.
            Ok((true, None)) if matches!(inner.as_ref(), crate::TypeSchema::Unit) => {
                "Some(())".to_string()
            }
            _ => format_value(value),
        },
        crate::TypeSchema::Unit if matches!(value, Value::Null) => "()".to_string(),
        crate::TypeSchema::Result { ok, err } => match crate::result::payload(value) {
            Ok((true, payload)) => format!("Ok({})", format_logical_value(payload, ok)),
            Ok((false, payload)) => format!("Err({})", format_logical_value(payload, err)),
            Err(_) => format_value(value),
        },
        _ => format_value(value),
    }
}

fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Int(value) => value.to_string(),
        Value::Float(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::String(value) => value.as_str().to_string(),
        Value::Bytes(value) => format_bytes(value.as_ref()),
        Value::Array(values) => {
            let parts = values
                .iter()
                .map(format_value)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{parts}]")
        }
        Value::Map(entries) => {
            let parts = entries
                .iter()
                .map(|(key, value)| format!("{}: {}", format_value(key), format_value(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{parts}}}")
        }
        Value::Callable(callable) => format!("<callable#{}>", callable.prototype_id),
    }
}

fn format_bytes(bytes: &[u8]) -> String {
    let preview_len = bytes.len().min(16);
    let mut preview = String::with_capacity(preview_len * 2);
    for byte in &bytes[..preview_len] {
        preview.push(hex_nibble(byte >> 4));
        preview.push(hex_nibble(byte & 0x0F));
    }
    if bytes.len() > preview_len {
        format!("bytes[len={} hex={}..]", bytes.len(), preview)
    } else {
        format!("bytes[len={} hex={}]", bytes.len(), preview)
    }
}

fn hex_nibble(value: u8) -> char {
    match value {
        0..=9 => char::from(b'0' + value),
        10..=15 => char::from(b'a' + (value - 10)),
        _ => unreachable!("hex nibble out of range"),
    }
}

#[cfg(test)]
mod tests {
    use crate as vm;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{
        CliConfig, CliHostBinding, bind_file_runner_imports, parse_cli_args, prepare_aot_for_cli,
        register_imports, run_main_with_args, try_new_cli_vm_from_standalone_aot, usage_text,
    };
    use vm::{
        CallOutcome, CallReturn, CompileSourceFileOptions, HostApiBuilder, HostApiCatalog,
        HostFunctionRegistry, HostFunctionSchema, HostImport, HostImportSchema, HostParamSchema,
        HostTypeSchema, OpCode, Program, SourceFlavor, Value, ValueType, Vm, VmError, VmStatus,
    };

    fn s(value: &str) -> String {
        value.to_string()
    }

    #[test]
    fn cli_build_features_report_compiled_capabilities() {
        let features = super::cli_build_features();

        #[cfg(all(feature = "sqlite", not(target_family = "wasm")))]
        let mut modules = vec!["bytes", "io", "re", "json", "jit", "math"];
        #[cfg(not(all(feature = "sqlite", not(target_family = "wasm"))))]
        let modules = ["bytes", "io", "re", "json", "jit", "math"];
        #[cfg(all(feature = "sqlite", not(target_family = "wasm")))]
        modules.push("sqlite");
        assert_eq!(
            features,
            vec![
                cfg!(feature = "cranelift-jit").then_some("cranelift-jit".to_string()),
                cfg!(feature = "runtime").then_some("runtime".to_string()),
                CompileSourceFileOptions::default()
                    .module_override_source("stdlib/rss/strings.rss")
                    .is_some()
                    .then_some("stdlibs".to_string()),
                Some(format!("modules={}", modules.join(", "))),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
        );
        assert!(!super::cli_build_feature_summary().contains("enabled"));
    }

    fn native_aot_supported() -> bool {
        (cfg!(target_arch = "x86_64")
            && (cfg!(target_os = "windows") || (cfg!(unix) && !cfg!(target_os = "macos"))))
            || (cfg!(target_arch = "aarch64")
                && (cfg!(target_os = "linux") || cfg!(target_os = "macos")))
    }

    fn unique_artifact_path() -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        path.push(format!("pd-vm-run-aot-{}-{stamp}.pat", std::process::id()));
        path
    }

    fn run_repl_snippet_and_sync(session: &mut super::ReplSession, snippet: &str) -> Vm {
        let compiled =
            super::compile_repl_snippet(snippet, &session.locals).expect("compile should succeed");
        let moved_by_rebinding =
            super::repl_locals_moved_by_rebinding(&compiled.compiled.program, &session.locals);
        let mut vm = Vm::new(
            compiled
                .compiled
                .program
                .with_local_count(compiled.compiled.locals),
        );
        super::configure_cli_vm(&mut vm);
        let imports = vm.program().imports.clone();
        super::register_imports(&mut vm, &imports).expect("register should succeed");
        super::seed_repl_vm_locals(&mut vm, &session.locals).expect("locals should restore");
        loop {
            match vm.run().expect("snippet should run") {
                VmStatus::Halted => break,
                VmStatus::Yielded => continue,
                VmStatus::Waiting(_) => vm
                    .wait_for_host_op_blocking()
                    .expect("snippet should not block"),
            }
        }
        super::sync_repl_session(&vm, &compiled.bindings, &moved_by_rebinding, session);
        vm
    }

    #[test]
    fn logical_display_renders_option_none_from_schema() {
        let rendered = super::format_logical_value(
            &crate::option::none_carrier(),
            &crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)),
        );
        assert_eq!(rendered, "None");
    }

    #[test]
    fn logical_display_restores_canonical_tag_only_some_unit() {
        let tag_only = crate::Value::map(vec![(
            crate::Value::string("tag"),
            crate::Value::Bool(true),
        )]);
        let rendered = super::format_logical_value(
            &tag_only,
            &crate::TypeSchema::Option(Box::new(crate::TypeSchema::Unit)),
        );
        assert_eq!(rendered, "Some(())");
        let non_unit = super::format_logical_value(
            &tag_only,
            &crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)),
        );
        assert!(
            !non_unit.contains("Some("),
            "tag-only Some must not satisfy a non-Unit schema: {non_unit}"
        );
    }

    #[test]
    fn root_result_join_float_production_sync_and_nullable_effects() {
        for (source, value, effect) in [
            (
                "let maybe: Option<float> = Some(2.5); let y = if true => { maybe } else => { None };",
                crate::option::some_carrier(Value::Float(2.5)),
                false,
            ),
            (
                "let flag = true; let mut x = 1; let maybe: Option<float> = Some(3.5); let y = if flag => { x = 2.5; maybe } else => { x = 2.5; None };",
                crate::option::some_carrier(Value::Float(3.5)),
                true,
            ),
            (
                "let flag = false; let mut x = 1; let maybe: Option<float> = Some(3.5); let y = if flag => { x = 2.5; maybe } else => { x = 2.5; None };",
                crate::option::none_carrier(),
                true,
            ),
        ] {
            let mut session = super::ReplSession::default();
            run_repl_snippet_and_sync(&mut session, source);
            assert_eq!(
                session.locals["y"].schema,
                Some(crate::TypeSchema::Option(Box::new(
                    crate::TypeSchema::Float
                )))
            );
            assert!(!session.locals["y"].optional);
            assert_eq!(session.locals["y"].value, value);
            if effect {
                assert_eq!(session.locals["x"].schema, Some(crate::TypeSchema::Float));
                assert!(!session.locals["x"].optional);
                let next =
                    run_repl_snippet_and_sync(&mut session, "let checked: float = x; checked;");
                assert_eq!(next.stack(), &[Value::Float(2.5)]);
            }
            let next = run_repl_snippet_and_sync(&mut session, "let following = y; following;");
            assert_eq!(next.stack(), &[value]);
            assert_eq!(
                session.locals["following"].schema,
                Some(crate::TypeSchema::Option(Box::new(
                    crate::TypeSchema::Float
                )))
            );
            assert!(!session.locals["following"].optional);
        }
    }

    #[test]
    fn root_result_join_named_production_sync_keeps_host_identity() {
        let named = crate::HostStructSchema::new(
            "ResultJoinRoot",
            vec![crate::HostStructField::new(
                "value",
                crate::HostTypeSchema::Int,
            )],
        );
        let mut builder = crate::HostApiBuilder::new();
        builder.named_struct(named.clone());
        builder.function(crate::HostFunctionSchema::with_return(
            "resultjoin::origin",
            vec![],
            crate::HostTypeSchema::Option(Box::new(named.as_type())),
        ));
        let catalog = std::sync::Arc::new(builder.build().unwrap());
        let options = CompileSourceFileOptions::default()
            .with_host_api_catalog(std::sync::Arc::clone(&catalog));
        fn origin(_: &mut Vm, _: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            Ok(crate::CallOutcome::Return(crate::return_one(
                crate::option::some_carrier(Value::map(vec![(
                    Value::string("value"),
                    Value::Int(42),
                )])),
            )))
        }
        let mut registry = crate::HostFunctionRegistry::new();
        registry
            .register_catalog_static(
                crate::catalog_import_schemas(&catalog, "resultjoin::origin").remove(0),
                origin,
            )
            .unwrap();
        for (expression, flag, is_null) in [
            ("if flag => { maybe } else => { None }", true, false),
            ("if flag => { None } else => { maybe }", false, false),
            ("if flag => { maybe } else => { None }", false, true),
            ("if flag => { None } else => { maybe }", true, true),
            ("match choice { 1 => maybe, _ => None }", true, false),
            ("match choice { 1 => None, _ => maybe }", false, false),
        ] {
            let source = format!(
                "let flag = {flag}; let choice = if flag => {{ 1 }} else => {{ 2 }}; let maybe: Option<ResultJoinRoot> = resultjoin::origin(); let y = {expression};"
            );
            let mut session = super::ReplSession::default();
            for snippet in [
                source.as_str(),
                "let following = y; match following { None => true, Some(_) => false };",
            ] {
                let compiled =
                    super::compile_repl_snippet_with_options(snippet, &session.locals, &options)
                        .unwrap();
                let moved = super::repl_locals_moved_by_rebinding(
                    &compiled.compiled.program,
                    &session.locals,
                );
                let mut machine = Vm::new(compiled.compiled.program);
                registry.bind_vm_cached(&mut machine).unwrap();
                super::seed_repl_vm_locals(&mut machine, &session.locals).unwrap();
                assert_eq!(machine.run().unwrap(), VmStatus::Halted);
                super::sync_repl_session(&machine, &compiled.bindings, &moved, &mut session);
                let name = if snippet == source { "y" } else { "following" };
                assert_eq!(
                    session.locals[name].schema,
                    Some(crate::TypeSchema::Option(Box::new(
                        crate::TypeSchema::Named("ResultJoinRoot".into(), vec![])
                    )))
                );
                assert!(!session.locals[name].optional);
                let absent = session.locals[name].value == crate::option::none_carrier();
                assert_eq!(absent, is_null, "{expression}");
                if !is_null {
                    let (some, payload) = crate::option::payload(&session.locals[name].value)
                        .expect("named option carrier");
                    assert!(some);
                    let Value::Map(fields) = payload.expect("some payload") else {
                        panic!("named payload");
                    };
                    assert_eq!(fields.get(&Value::string("value")), Some(&Value::Int(42)));
                }
                if name == "following" {
                    assert_eq!(machine.stack(), &[Value::Bool(is_null)]);
                }
            }
        }
    }

    #[test]
    fn root_expression_effects_conditional_float_binding_session_and_next_snippet() {
        let source =
            "let mut x = 1; let ignored = if true => { x = 2.5; 0 } else => { x = 2.5; 0 };";
        let mut session = super::ReplSession::default();
        let compiled = super::compile_repl_snippet(source, &session.locals).unwrap();
        let binding = compiled.bindings.iter().find(|b| b.name == "x").unwrap();
        let schema = binding.schema.clone();
        #[cfg(all(feature = "cranelift-jit", target_arch = "x86_64"))]
        {
            let mut native = Vm::new(compiled.compiled.program.clone());
            native.compile_aot().unwrap();
            assert!(native.has_aot_program());
            assert_eq!(native.run().unwrap(), VmStatus::Halted);
            let slot = native.debug_info().unwrap().local_index("x").unwrap() as usize;
            assert_eq!(native.locals()[slot], Value::Float(2.5));
            assert!(native.aot_exec_count() > 0);
        }
        let moved =
            super::repl_locals_moved_by_rebinding(&compiled.compiled.program, &session.locals);
        let mut machine = Vm::new(compiled.compiled.program);
        assert_eq!(machine.run().unwrap(), VmStatus::Halted);
        let slot = machine.debug_info().unwrap().local_index("x").unwrap() as usize;
        assert_eq!(machine.locals()[slot], Value::Float(2.5));
        super::sync_repl_session(&machine, &compiled.bindings, &moved, &mut session);
        let next = super::compile_repl_snippet("let y: float = x; y;", &session.locals);
        println!(
            "root expression effects: returned={schema:?}, synced={:?}, value={:?}, next={:?}",
            session.locals["x"].schema,
            session.locals["x"].value,
            next.as_ref()
                .map(|_| "compiled")
                .map_err(|e| format!("{e:?}"))
        );
        assert_eq!(schema, Some(crate::TypeSchema::Float));
        assert_eq!(session.locals["x"].schema, Some(crate::TypeSchema::Float));
        assert!(!session.locals["x"].optional);
        assert!(session.locals["x"].mutable);
        assert!(!session.locals["x"].moved);
        assert!(next.is_ok());
        let next_vm = run_repl_snippet_and_sync(&mut session, "let y: float = x; y;");
        assert_eq!(next_vm.stack(), &[Value::Float(2.5)]);
        assert_eq!(session.locals["y"].value, Value::Float(2.5));
    }

    #[test]
    fn root_expression_effects_nested_blocks_and_shadow_slots() {
        for (source, expected) in [
            (
                "let mut x = 1; let ignored = if true => { let inner = if true => { x = 2.5; 0 } else => { x = 2.5; 0 }; 0 } else => { x = 2.5; 0 };",
                crate::TypeSchema::Float,
            ),
            (
                "let mut x = 1; let ignored = if true => { let inner = 0; if true => { x = 2.5; 0 } else => { x = 2.5; 0 } } else => { x = 2.5; 0 };",
                crate::TypeSchema::Float,
            ),
            (
                "let mut x = 1; let ignored = if true => { let mut local = 2.0; local = 2.5; 0 } else => { 0 };",
                crate::TypeSchema::Int,
            ),
        ] {
            let mut session = super::ReplSession::default();
            let compiled = super::compile_repl_snippet(source, &session.locals).unwrap();
            let x = compiled.bindings.iter().find(|b| b.name == "x").unwrap();
            assert_eq!(x.schema, Some(expected.clone()), "{source}");
            // Scope-local observations must not change the existing root.
            run_repl_snippet_and_sync(&mut session, source);
            assert_eq!(session.locals["x"].schema, Some(expected.clone()));
            let next = if expected == crate::TypeSchema::Float {
                "let y: float = x; y;"
            } else {
                "let y: int = x; y;"
            };
            let machine = run_repl_snippet_and_sync(&mut session, next);
            let value = if expected == crate::TypeSchema::Float {
                Value::Float(2.5)
            } else {
                Value::Int(1)
            };
            assert_eq!(machine.stack(), &[value]);
        }
    }

    #[test]
    fn root_expression_effects_initializer_assignment_and_arguments_are_ordered() {
        for source in [
            "let mut x = 1; let y = if true => { x = 2.5; x } else => { x = 2.5; x };",
            "let mut x = 1; let mut y = 0.5; y = if true => { x = 2.5; x } else => { x = 2.5; x };",
            "let mut x = 1; fn f(a: int, b: int) -> int { a + b } let ignored = f(if true => { x = 2.5; 0 } else => { x = 2.5; 0 }, if true => { x = 3.5; 0 } else => { x = 3.5; 0 }); let y = if true => { x = 2.5; x } else => { x = 2.5; x };",
        ] {
            let mut session = super::ReplSession::default();
            let compiled = super::compile_repl_snippet(source, &session.locals).unwrap();
            for name in ["x", "y"] {
                assert_eq!(
                    compiled
                        .bindings
                        .iter()
                        .find(|b| b.name == name)
                        .unwrap()
                        .schema,
                    Some(crate::TypeSchema::Float),
                    "{source}: {name}"
                );
            }
            run_repl_snippet_and_sync(&mut session, source);
            assert_eq!(session.locals["x"].value, Value::Float(2.5));
            assert_eq!(session.locals["y"].value, Value::Float(2.5));
            let machine = run_repl_snippet_and_sync(&mut session, "let z: float = y; z;");
            assert_eq!(machine.stack(), &[Value::Float(2.5)]);
        }
    }

    #[test]
    fn root_expression_effects_preserve_evaluated_operands_before_later_writes() {
        let source =
            "let mut x = 1; let y = x + (if true => { x = 2.5; 1 } else => { x = 2.5; 1 });";
        let mut session = super::ReplSession::default();
        let compiled = super::compile_repl_snippet(source, &session.locals).unwrap();
        assert_eq!(
            compiled
                .bindings
                .iter()
                .find(|b| b.name == "x")
                .unwrap()
                .schema,
            Some(crate::TypeSchema::Float)
        );
        assert_eq!(
            compiled
                .bindings
                .iter()
                .find(|b| b.name == "y")
                .unwrap()
                .schema,
            Some(crate::TypeSchema::Int)
        );
        run_repl_snippet_and_sync(&mut session, source);
        assert_eq!(session.locals["x"].value, Value::Float(2.5));
        assert_eq!(session.locals["y"].value, Value::Int(2));
        let machine = run_repl_snippet_and_sync(&mut session, "let z: int = y; z;");
        assert_eq!(machine.stack(), &[Value::Int(2)]);
    }

    #[test]
    fn root_expression_effects_optional_named_alternatives_remain_checked() {
        for assign in [
            "let ignored = if true => { x = Some(2.5); 0 } else => { x = Some(2.5); 0 };",
            "let ignored = if true => { x = Some(2.5); 0 } else => { 0 };",
            "let ignored = if false => { x = Some(2.5); 0 } else => { 0 };",
        ] {
            let source = format!("let mut x: Option<float> = None; {assign}");
            let mut session = super::ReplSession::default();
            let compiled = super::compile_repl_snippet(&source, &session.locals).unwrap();
            let x = compiled.bindings.iter().find(|b| b.name == "x").unwrap();
            assert_eq!(
                x.schema,
                Some(crate::TypeSchema::Option(Box::new(
                    crate::TypeSchema::Float
                )))
            );
            assert!(!x.optional);
            run_repl_snippet_and_sync(&mut session, &source);
            assert_eq!(
                session.locals["x"].schema,
                Some(crate::TypeSchema::Option(Box::new(
                    crate::TypeSchema::Float
                )))
            );
            assert!(!session.locals["x"].optional);
            let value = session.locals["x"].value.clone();
            run_repl_snippet_and_sync(&mut session, "let y: Option<float> = x;");
            assert_eq!(session.locals["y"].value, value);
            assert_eq!(session.locals["y"].schema, x.schema);
            assert!(!session.locals["y"].optional);
        }
        for condition in ["true", "false"] {
            let source = format!(
                "struct EffectRoot {{ value: int }} let mut x: Option<EffectRoot> = None; let ignored = if {condition} => {{ x = Some({{ value: 41 }}); 0 }} else => {{ 0 }};"
            );
            let mut session = super::ReplSession::default();
            let compiled = super::compile_repl_snippet(&source, &session.locals).unwrap();
            let x = compiled.bindings.iter().find(|b| b.name == "x").unwrap();
            let control = super::compile_repl_snippet(
                "struct EffectRoot { value: int } let mut x: Option<EffectRoot> = None;",
                &BTreeMap::new(),
            )
            .unwrap();
            let checked_named = control
                .bindings
                .iter()
                .find(|b| b.name == "x")
                .unwrap()
                .schema
                .clone();
            assert!(matches!(
                &checked_named,
                Some(crate::TypeSchema::Option(inner))
                    if matches!(inner.as_ref(), crate::TypeSchema::Named(name, args) if !name.is_empty() && args.is_empty())
            ));
            assert_eq!(x.schema, checked_named);
            assert!(!x.optional);
            run_repl_snippet_and_sync(&mut session, &source);
            assert_eq!(session.locals["x"].schema, x.schema);
            assert!(!session.locals["x"].optional);
            run_repl_snippet_and_sync(&mut session, "match x { None => true, Some(_) => false };");
        }
    }

    #[test]
    fn root_expression_effects_keep_named_field_literal_key_schema() {
        let source = "struct EffectRoot { value: int } let root: EffectRoot = { value: 41 }; let field = root?.value;";
        let mut session = super::ReplSession::default();
        let compiled = super::compile_repl_snippet(source, &session.locals).unwrap();
        let field = compiled
            .bindings
            .iter()
            .find(|b| b.name == "field")
            .unwrap();
        assert_eq!(
            field.schema,
            Some(crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)))
        );
        assert!(!field.optional);
        run_repl_snippet_and_sync(&mut session, source);
        assert!(matches!(session.locals["field"].value, Value::Map(_)));
        assert_eq!(
            session.locals["field"].schema,
            Some(crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)))
        );
        assert!(!session.locals["field"].optional);
        let machine = run_repl_snippet_and_sync(&mut session, "field.unwrap_or(0);");
        assert_eq!(machine.stack(), &[Value::Int(41)]);
    }

    #[test]
    fn root_expression_effects_declared_violation_denies_guest_effects() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn hit(_: &mut Vm, _: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(crate::CallOutcome::Return(crate::return_one(Value::Int(0))))
        }
        let mut builder = crate::HostApiBuilder::new();
        builder.function(crate::HostFunctionSchema::with_return(
            "effects::hit",
            vec![],
            crate::HostTypeSchema::Int,
        ));
        let catalog = Arc::new(builder.build().unwrap());
        let options =
            CompileSourceFileOptions::default().with_host_api_catalog(Arc::clone(&catalog));
        let mut registry = crate::HostFunctionRegistry::new();
        registry
            .register_catalog_static(
                crate::catalog_import_schemas(&catalog, "effects::hit").remove(0),
                hit,
            )
            .unwrap();
        let source = "let mut x: int = 1; let ignored = if true => { effects::hit(); x = 2.5; 0 } else => { effects::hit(); x = 2.5; 0 };";
        let result = super::compile_repl_snippet_with_options(source, &BTreeMap::new(), &options);
        if let Ok(compiled) = &result {
            let mut machine = Vm::new(compiled.compiled.program.clone());
            registry.bind_vm_cached(&mut machine).unwrap();
            machine.run().unwrap();
        }
        assert!(
            result.is_err(),
            "declared schema violation must reject compilation"
        );
        assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn final_layout_repl_sync_preserves_checked_named_optional_state() {
        use crate::{
            HostApiBuilder, HostFunctionRegistry, HostFunctionSchema, HostStructField,
            HostStructSchema, HostTypeSchema,
        };
        let named = HostStructSchema::new(
            "RootNamedOptional",
            vec![HostStructField::new("value", HostTypeSchema::Int)],
        );
        let mut builder = HostApiBuilder::new();
        builder.named_struct(named.clone());
        builder.function(HostFunctionSchema::with_return(
            "layout::root",
            vec![],
            named.as_type(),
        ));
        builder.function(HostFunctionSchema::with_return(
            "layout::maybe",
            vec![],
            HostTypeSchema::Option(Box::new(named.as_type())),
        ));
        builder.function(HostFunctionSchema::with_return(
            "layout::read",
            vec![crate::HostParamSchema::value("root", named.as_type())],
            HostTypeSchema::Int,
        ));
        builder.function(HostFunctionSchema::with_return(
            "layout::observe",
            vec![crate::HostParamSchema::value(
                "value",
                HostTypeSchema::Option(Box::new(named.as_type())),
            )],
            HostTypeSchema::Bool,
        ));
        let catalog = std::sync::Arc::new(builder.build().unwrap());
        let options = CompileSourceFileOptions::default().with_host_api_catalog(std::sync::Arc::clone(&catalog))
            .with_module_override_source("calibration.rss", "let a = 101; let b = 102; let c = 103; let d = 104; let e = 105; let f = 106; let g = 107; let h = 108; let i = 109; pub fn value() -> int { 1 }");
        fn root(_: &mut Vm, _: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            Ok(crate::CallOutcome::Return(crate::return_one(Value::map(
                vec![(Value::string("value"), Value::Int(41))],
            ))))
        }
        fn maybe(_: &mut Vm, _: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            Ok(crate::CallOutcome::Return(crate::return_one(
                crate::option::none_carrier(),
            )))
        }
        fn read(_: &mut Vm, args: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            let Value::Map(fields) = &args[0] else {
                return Err(crate::VmError::TypeMismatch("RootNamedOptional"));
            };
            Ok(crate::CallOutcome::Return(crate::return_one(
                fields.get(&Value::string("value")).unwrap().clone(),
            )))
        }
        fn observe(_: &mut Vm, args: &[Value]) -> crate::VmResult<crate::CallOutcome> {
            if !matches!(args.first(), Some(Value::Map(_))) {
                return Err(crate::VmError::TypeMismatch("Option<RootNamedOptional>"));
            }
            Ok(crate::CallOutcome::Return(crate::return_one(Value::Bool(
                true,
            ))))
        }
        let mut registry = HostFunctionRegistry::new();
        for (name, handler) in [
            ("layout::root", root as crate::StaticHostFunction),
            ("layout::maybe", maybe),
            ("layout::read", read),
            ("layout::observe", observe),
        ] {
            registry
                .register_catalog_static(
                    crate::catalog_import_schemas(&catalog, name).remove(0),
                    handler,
                )
                .unwrap();
        }
        let large_callee = format!(
            "use calibration; fn f() -> int {{ {} t256 }} f();",
            (0..257)
                .map(|i| format!("let t{i} = {i};"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let first_combined = format!(
            "let mut root = layout::root(); let mut maybe = layout::maybe(); {large_callee}"
        );
        let recursive_capture = format!(
            "use calibration; fn recurse(n: int) -> int {{ if n == 0 => {{ 0 }} else => {{ 1 + recurse(n - 1) }} }} fn large() -> int {{ let delta = layout::read(root); let add = |value| value + delta; {} add(t256) + recurse(3) }} large();",
            (0..257)
                .map(|i| format!("let t{i} = {i};"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        for (initial, mutable) in [
            (
                "let root = layout::root(); let maybe = layout::maybe();",
                false,
            ),
            (first_combined.as_str(), true),
        ] {
            let mut session = super::ReplSession::default();
            for source in [
                initial,
                "use calibration; layout::read(root); layout::observe(maybe); calibration::value();",
                "use calibration; calibration::value();",
                large_callee.as_str(),
                recursive_capture.as_str(),
                if mutable {
                    "root = layout::root();"
                } else {
                    "layout::read(root); layout::observe(maybe);"
                },
                "layout::read(root); layout::observe(maybe);",
            ] {
                let compiled =
                    super::compile_repl_snippet_with_options(source, &session.locals, &options)
                        .unwrap();
                let moved = super::repl_locals_moved_by_rebinding(
                    &compiled.compiled.program,
                    &session.locals,
                );
                let mut machine = Vm::new(compiled.compiled.program);
                registry.bind_vm_cached(&mut machine).unwrap();
                super::seed_repl_vm_locals(&mut machine, &session.locals).unwrap();
                assert_eq!(machine.run().unwrap(), VmStatus::Halted);
                assert_ne!(
                    machine.debug_info().unwrap().local_index("root"),
                    machine.debug_info().unwrap().local_index("maybe"),
                    "independent persistent roots require distinct physical slots"
                );
                if source == large_callee {
                    assert_eq!(machine.stack(), &[Value::Int(256)]);
                    assert!(
                        machine
                            .program()
                            .callable_prototypes
                            .iter()
                            .all(|p| p.frame_local_count < 257)
                    );
                }
                let map = machine.program().type_map.as_ref().unwrap();
                println!("backend-map source={source:?} map={map:?}");
                let mut expected = Vec::new();
                for (name, optional, value) in [
                    (
                        "root",
                        false,
                        Value::map(vec![(Value::string("value"), Value::Int(41))]),
                    ),
                    ("maybe", false, crate::option::none_carrier()),
                ] {
                    let slot = machine.debug_info().unwrap().local_index(name).unwrap() as usize;
                    let named = crate::TypeSchema::Named("RootNamedOptional".into(), vec![]);
                    let schema = if name == "maybe" {
                        crate::TypeSchema::Option(Box::new(named))
                    } else {
                        named
                    };
                    let binding = compiled
                        .bindings
                        .iter()
                        .find(|binding| binding.name == name)
                        .unwrap();
                    assert_eq!(
                        binding.schema,
                        Some(schema.clone()),
                        "{source}: projected {name} at final debug slot {slot}"
                    );
                    assert_eq!(
                        binding.optional, optional,
                        "{source}: projected {name} at {slot}"
                    );
                    if source == large_callee && name == "maybe" {
                        // The same physical index also summarizes an Int callee
                        // local. Backend observations remain frame-aggregate.
                        // Option is a schema, not the legacy optional bit, so
                        // that aggregate slot is not optional.
                        assert_eq!(map.local_schemas[slot], Some(crate::TypeSchema::Int));
                        assert!(!map.optional_slots[slot]);
                    }
                    assert_eq!(machine.locals()[slot], value, "{source}: {name} at {slot}");
                    println!(
                        "final-layout source={source:?} name={name} slot={slot} locals={} schema={:?} optional={} value={:?}",
                        machine.locals().len(),
                        binding.schema,
                        binding.optional,
                        machine.locals()[slot]
                    );
                    expected.push((
                        name,
                        super::ReplSessionLocal {
                            value,
                            mutable,
                            schema: Some(schema),
                            optional,
                            moved: false,
                        },
                    ));
                }
                super::sync_repl_session(&machine, &compiled.bindings, &moved, &mut session);
                for (name, state) in expected {
                    assert_eq!(session.locals[name], state, "{source}: {name}");
                    println!("final-layout synced {name}={:?}", session.locals[name]);
                }
            }
        }
    }

    #[test]
    fn register_imports_binds_cached_cli_host_registry_plan() {
        let imports = vec![
            HostImport {
                name: "print".to_string(),
                arity: 1,
                return_type: ValueType::Unknown,
            },
            HostImport {
                name: "echo".to_string(),
                arity: 1,
                return_type: ValueType::Unknown,
            },
        ];
        let program =
            Program::with_imports_and_debug(vec![], vec![OpCode::Ret as u8], imports.clone(), None);

        let mut first = Vm::new(program.clone());
        register_imports(&mut first, &imports).expect("first vm should bind imports");
        assert_eq!(first.bound_function_count(), 2);

        let mut second = Vm::new(program);
        register_imports(&mut second, &imports).expect("second vm should reuse cached plan");
        assert_eq!(second.bound_function_count(), 2);
    }

    fn schema_catalog() -> Arc<HostApiCatalog> {
        static CATALOG: OnceLock<Arc<HostApiCatalog>> = OnceLock::new();
        Arc::clone(CATALOG.get_or_init(|| {
            let mut builder = HostApiBuilder::new();
            builder.function(HostFunctionSchema::with_return(
                "acme::triple",
                vec![HostParamSchema::value("value", HostTypeSchema::Int)],
                HostTypeSchema::Int,
            ));
            builder.function(HostFunctionSchema::with_return(
                "acme::sink",
                vec![HostParamSchema::value("value", HostTypeSchema::Int)],
                HostTypeSchema::Unit,
            ));
            builder.function(HostFunctionSchema::new("acme::mark", vec![]));
            Arc::new(builder.build().expect("test catalog must be valid"))
        }))
    }

    fn schema_options() -> CompileSourceFileOptions {
        CompileSourceFileOptions::default().with_host_api_catalog(schema_catalog())
    }

    fn file_runner_runtime() -> super::CliRuntime {
        super::CliRuntime {
            binary_name: "pd-vm-file-runner-test",
            default_source: "examples/example.rss",
            compile_options: schema_options,
        }
    }

    fn exact_schema(name: &str) -> HostImportSchema {
        let catalog = schema_catalog();
        let function = catalog
            .function(name)
            .expect("test catalog function should exist");
        HostImportSchema::from_function(&catalog, function)
    }

    fn exact_guest_source() -> &'static str {
        "use acme;\nlet value = acme::triple(14);\nacme::sink(value);\n"
    }

    fn compile_exact_fixture() -> Program {
        let compiled = vm::compile_source_with_flavor_and_options(
            exact_guest_source(),
            SourceFlavor::RustScript,
            schema_options(),
        )
        .expect("exact catalog fixture should compile");
        compiled.program.with_local_count(compiled.locals)
    }

    fn triple_adapter(_vm: &mut Vm, _args: &[Value]) -> Result<CallOutcome, VmError> {
        Ok(CallOutcome::Return(CallReturn::one(Value::Int(42))))
    }

    // Register callbacks and host adapters run on the calling test thread.
    // bind_file_runner_imports calls register directly. The interpreter and
    // the non-yielding AOT bridge both invoke the adapter inline on the VM
    // thread. Compilation may hop to a helper thread, but it does not write
    // these observers, so a thread-local cell isolates parallel libtest
    // workers without a process-global lock.
    thread_local! {
        static SINK_VALUE: Cell<i64> = const { Cell::new(i64::MIN) };
        static RECORD_CALLBACKS: Cell<usize> = const { Cell::new(0) };
        static DISPATCH_CALLBACKS: Cell<usize> = const { Cell::new(0) };
        static MARK_CALLS: Cell<usize> = const { Cell::new(0) };
        static EMIT_CALLBACKS: Cell<usize> = const { Cell::new(0) };
        static AOT_CALLBACKS: Cell<usize> = const { Cell::new(0) };
        static HTTP_CALLBACKS: Cell<usize> = const { Cell::new(0) };
        static EMPTY_CALLBACKS: Cell<usize> = const { Cell::new(0) };
    }

    fn observed_sink() -> i64 {
        SINK_VALUE.with(|cell| cell.get())
    }

    fn set_observed_sink(value: i64) {
        SINK_VALUE.with(|cell| cell.set(value));
    }

    fn observed_count(counter: &'static std::thread::LocalKey<Cell<usize>>) -> usize {
        counter.with(|cell| cell.get())
    }

    fn set_observed_count(counter: &'static std::thread::LocalKey<Cell<usize>>, value: usize) {
        counter.with(|cell| cell.set(value));
    }

    fn add_observed_count(counter: &'static std::thread::LocalKey<Cell<usize>>) {
        counter.with(|cell| cell.set(cell.get().wrapping_add(1)));
    }

    fn sink_adapter(_vm: &mut Vm, args: &[Value]) -> Result<CallOutcome, VmError> {
        let value = match args.first() {
            Some(Value::Int(value)) => *value,
            _ => return Err(VmError::TypeMismatch("int")),
        };
        set_observed_sink(value);
        Ok(CallOutcome::Return(CallReturn::one(Value::Null)))
    }

    fn register_triple(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        registry.register_exact_static(
            "acme::triple",
            1,
            exact_schema("acme::triple"),
            triple_adapter,
        )?;
        Ok(())
    }

    fn register_flow_exact(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        register_triple(registry)?;
        registry.register_exact_static(
            "acme::sink",
            1,
            exact_schema("acme::sink"),
            sink_adapter,
        )?;
        Ok(())
    }

    fn register_triple_wrong_fingerprint(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        let mut schema = exact_schema("acme::triple");
        schema.fingerprint =
            vm::HostApiFingerprint::from_wire(schema.fingerprint.as_u64().wrapping_add(1));
        registry.register_exact_static("acme::triple", 1, schema, triple_adapter)?;
        Ok(())
    }

    fn register_flow_wrong_triple_fingerprint(
        registry: &mut HostFunctionRegistry,
    ) -> vm::VmResult<()> {
        register_triple_wrong_fingerprint(registry)?;
        registry.register_exact_static(
            "acme::sink",
            1,
            exact_schema("acme::sink"),
            sink_adapter,
        )?;
        Ok(())
    }

    fn register_for_emit(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&EMIT_CALLBACKS);
        register_triple(registry)
    }

    fn register_for_aot(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&AOT_CALLBACKS);
        register_flow_exact(registry)
    }

    fn register_for_record(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&RECORD_CALLBACKS);
        register_flow_exact(registry)
    }

    fn register_for_http(_registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&HTTP_CALLBACKS);
        Ok(())
    }

    fn register_for_empty(_registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&EMPTY_CALLBACKS);
        Ok(())
    }

    fn mark_adapter(_vm: &mut Vm, _args: &[Value]) -> Result<CallOutcome, VmError> {
        add_observed_count(&MARK_CALLS);
        Ok(CallOutcome::Return(CallReturn::one(Value::Null)))
    }

    fn failing_register(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        registry.register_exact_static(
            "acme::mark",
            0,
            exact_schema("acme::mark"),
            mark_adapter,
        )?;
        Err(VmError::HostError("callback refused".to_string()))
    }

    fn temp_cli_path(stem: &str, extension: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "pd-vm-file-runner-{stem}-{}-{}.{extension}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct FileRunnerObserverSnapshot {
        sink: i64,
        record_callbacks: usize,
        dispatch_callbacks: usize,
        mark_calls: usize,
        emit_callbacks: usize,
        aot_callbacks: usize,
        http_callbacks: usize,
        empty_callbacks: usize,
    }

    fn publish_file_runner_observers(snapshot: FileRunnerObserverSnapshot) {
        set_observed_sink(snapshot.sink);
        set_observed_count(&RECORD_CALLBACKS, snapshot.record_callbacks);
        set_observed_count(&DISPATCH_CALLBACKS, snapshot.dispatch_callbacks);
        set_observed_count(&MARK_CALLS, snapshot.mark_calls);
        set_observed_count(&EMIT_CALLBACKS, snapshot.emit_callbacks);
        set_observed_count(&AOT_CALLBACKS, snapshot.aot_callbacks);
        set_observed_count(&HTTP_CALLBACKS, snapshot.http_callbacks);
        set_observed_count(&EMPTY_CALLBACKS, snapshot.empty_callbacks);
    }

    fn current_file_runner_observers() -> FileRunnerObserverSnapshot {
        FileRunnerObserverSnapshot {
            sink: observed_sink(),
            record_callbacks: observed_count(&RECORD_CALLBACKS),
            dispatch_callbacks: observed_count(&DISPATCH_CALLBACKS),
            mark_calls: observed_count(&MARK_CALLS),
            emit_callbacks: observed_count(&EMIT_CALLBACKS),
            aot_callbacks: observed_count(&AOT_CALLBACKS),
            http_callbacks: observed_count(&HTTP_CALLBACKS),
            empty_callbacks: observed_count(&EMPTY_CALLBACKS),
        }
    }

    #[test]
    fn file_runner_test_observers_are_isolated_across_parallel_threads() {
        // Two test threads publish different callback and sink observations,
        // wait until both writes have happened, then read them back. Each
        // thread must still see only the observation it published.
        let barrier = std::sync::Barrier::new(2);
        let snapshots = [
            FileRunnerObserverSnapshot {
                sink: 11,
                record_callbacks: 3,
                dispatch_callbacks: 5,
                mark_calls: 7,
                emit_callbacks: 9,
                aot_callbacks: 11,
                http_callbacks: 13,
                empty_callbacks: 15,
            },
            FileRunnerObserverSnapshot {
                sink: 22,
                record_callbacks: 4,
                dispatch_callbacks: 6,
                mark_calls: 8,
                emit_callbacks: 10,
                aot_callbacks: 12,
                http_callbacks: 14,
                empty_callbacks: 16,
            },
        ];
        let observed = std::thread::scope(|scope| {
            let mut joins = Vec::new();
            for snapshot in snapshots {
                let barrier = &barrier;
                joins.push(scope.spawn(move || {
                    publish_file_runner_observers(snapshot);
                    barrier.wait();
                    current_file_runner_observers()
                }));
            }
            joins
                .into_iter()
                .map(|join| join.join().expect("observer thread should finish"))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            observed.as_slice(),
            snapshots.as_slice(),
            "callback and sink observers must stay isolated across parallel test threads"
        );
    }

    #[test]
    fn file_runner_usage_and_argument_gates() {
        let runtime = file_runner_runtime();
        for args in [vec![], vec![s("repl")], vec![s("--repl")]] {
            let error =
                run_main_with_args(&runtime, &args, CliHostBinding::FileRunner(register_triple))
                    .expect_err("file runner must reject a missing source or REPL mode");
            assert!(
                error.to_string().contains("requires a source path"),
                "unexpected file runner gate error: {error}"
            );
        }

        let error = run_main_with_args(
            &runtime,
            &[
                s("--aot-load"),
                s("missing.pat"),
                s("--emit-vmbc"),
                s("out.vmbc"),
            ],
            CliHostBinding::FileRunner(register_triple),
        )
        .expect_err("file runner must reject standalone aot load with emit");
        assert!(
            error.to_string().contains("standalone --aot-load"),
            "unexpected aot/emit gate error: {error}"
        );

        let usage = usage_text("pd-vm-file-runner-test", true);
        assert!(
            !usage.contains("REPL") && !usage.contains("repl"),
            "file runner help must not advertise REPL: {usage}"
        );
        assert!(
            usage.contains("--emit-vmbc"),
            "file runner help should list emit mode: {usage}"
        );
    }

    #[test]
    fn file_runner_emit_vmbc_skips_host_callback() {
        let source_path = temp_cli_path("emit-source", "rss");
        let output_path = temp_cli_path("emit-output", "vmbc");
        std::fs::write(&source_path, exact_guest_source()).expect("emit fixture should write");
        let before = observed_count(&EMIT_CALLBACKS);

        run_main_with_args(
            &file_runner_runtime(),
            &[
                s("--emit-vmbc"),
                output_path.display().to_string(),
                source_path.display().to_string(),
            ],
            CliHostBinding::FileRunner(register_for_emit),
        )
        .expect("source emit should compile without host binding");

        assert_eq!(
            observed_count(&EMIT_CALLBACKS),
            before,
            "source emit must not call the host callback"
        );
        let encoded = std::fs::read(&output_path).expect("emit output should read");
        assert!(!encoded.is_empty(), "emit output should not be empty");
        let decoded = vm::decode_program(&encoded).expect("emitted vmbc should decode");
        let expected = [exact_schema("acme::triple"), exact_schema("acme::sink")];
        assert_eq!(
            decoded
                .imports
                .iter()
                .map(|import| import.name.as_str())
                .collect::<Vec<_>>(),
            vec!["acme::triple", "acme::sink"],
            "emitted vmbc must keep the exact catalog imports"
        );
        let schemas = decoded.host_import_schemas();
        assert_eq!(schemas.len(), expected.len());
        for (decoded_schema, expected_schema) in schemas.iter().zip(expected.iter()) {
            let decoded_schema = decoded_schema
                .as_ref()
                .expect("emitted import must keep its full schema");
            assert_eq!(decoded_schema, expected_schema);
            assert_eq!(
                decoded_schema.fingerprint, expected_schema.fingerprint,
                "emitted import {} must keep the catalog fingerprint",
                expected_schema.name
            );
        }
        std::fs::remove_file(&source_path).expect("emit fixture cleanup");
        std::fs::remove_file(&output_path).expect("emit output cleanup");
    }

    fn leaked_path(path: &std::path::Path) -> &'static str {
        Box::leak(path.display().to_string().into_boxed_str())
    }

    fn runtime_with_default_source(default_source: &'static str) -> super::CliRuntime {
        super::CliRuntime {
            binary_name: "pd-vm-file-runner-test",
            default_source,
            compile_options: schema_options,
        }
    }

    #[test]
    fn file_runner_rejects_source_execution_without_explicit_source() {
        let source_path = temp_cli_path("default-guest", "rss");
        std::fs::write(&source_path, exact_guest_source()).expect("default guest should write");
        let runtime = runtime_with_default_source(leaked_path(&source_path));

        let legacy_record = temp_cli_path("legacy-default-record", "pdr");
        let legacy = run_main_with_args(
            &runtime,
            &[s("--record"), legacy_record.display().to_string()],
            CliHostBinding::Legacy,
        );
        let legacy_error =
            legacy.expect_err("legacy registry cannot bind the exact catalog import");
        assert!(
            legacy_error
                .to_string()
                .contains("unbound host import 'acme::triple'"),
            "legacy --record without a source must still fall back to default_source: {legacy_error}"
        );
        assert!(
            !legacy_record.exists(),
            "legacy bind failure must not write a recording"
        );

        let record_path = temp_cli_path("rejected-record", "pdr");
        let emit_path = temp_cli_path("rejected-emit", "vmbc");
        let aot_save_path = temp_cli_path("rejected-aot", "pat");
        let modes = [
            (
                "--record",
                vec![s("--record"), record_path.display().to_string()],
                Some(record_path.clone()),
            ),
            (
                "--emit-vmbc",
                vec![s("--emit-vmbc"), emit_path.display().to_string()],
                Some(emit_path.clone()),
            ),
            (
                "--aot-save",
                vec![s("--aot-save"), aot_save_path.display().to_string()],
                Some(aot_save_path.clone()),
            ),
            ("--fuel", vec![s("--fuel"), s("8")], None),
            (
                "--max-call-depth",
                vec![s("--max-call-depth"), s("4")],
                None,
            ),
        ];

        set_observed_sink(i64::MIN);
        let callbacks_before = observed_count(&RECORD_CALLBACKS);
        for (mode, args, artifact) in modes {
            let result = run_main_with_args(
                &runtime,
                &args,
                CliHostBinding::FileRunner(register_for_record),
            );
            let callbacks = observed_count(&RECORD_CALLBACKS);
            let sink = observed_sink();
            let artifact_exists = artifact.as_ref().is_some_and(|path| path.exists());
            assert!(
                result.is_err()
                    && callbacks == callbacks_before
                    && sink == i64::MIN
                    && !artifact_exists,
                "file runner {mode} without an explicit source must reject before default guest execution; result={result:?} callbacks={callbacks} sink={sink} artifact={artifact_exists}"
            );
            let error = result.expect_err("rejection already checked");
            assert!(
                error.to_string().contains("explicit source path"),
                "unexpected {mode} rejection: {error}"
            );
        }

        run_main_with_args(
            &runtime,
            &[s("--help")],
            CliHostBinding::FileRunner(register_for_record),
        )
        .expect("file runner help must not require a source path");
        run_main_with_args(
            &runtime,
            &[s("--version")],
            CliHostBinding::FileRunner(register_for_record),
        )
        .expect("file runner version must not require a source path");

        let disasm_program = Program::new(vec![], vec![OpCode::Ret as u8]);
        let disasm_path = temp_cli_path("disasm-input", "vmbc");
        std::fs::write(
            &disasm_path,
            vm::encode_program(&disasm_program).expect("disasm fixture should encode"),
        )
        .expect("disasm fixture should write");
        run_main_with_args(
            &runtime,
            &[s("--disasm-vmbc"), disasm_path.display().to_string()],
            CliHostBinding::FileRunner(register_for_record),
        )
        .expect("file runner disassembly must not require a source path");

        let view_path = temp_cli_path("view-input", "pdr");
        vm::VmRecording {
            program: disasm_program,
            frames: Vec::new(),
            terminal_status: Some(VmStatus::Halted),
        }
        .save_to_file(&view_path)
        .expect("view-record fixture should write");
        run_main_with_args(
            &runtime,
            &[s("--view-record"), view_path.display().to_string()],
            CliHostBinding::FileRunner(register_for_record),
        )
        .expect("file runner view-record must not require a source path");

        assert_eq!(observed_count(&RECORD_CALLBACKS), callbacks_before);
        assert_eq!(observed_sink(), i64::MIN);
        std::fs::remove_file(&source_path).expect("default guest cleanup");
        std::fs::remove_file(&disasm_path).expect("disasm fixture cleanup");
        std::fs::remove_file(&view_path).expect("view-record fixture cleanup");
    }

    fn register_dispatch_fail(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&DISPATCH_CALLBACKS);
        register_flow_exact(registry)?;
        Err(VmError::HostError("callback refused".to_string()))
    }

    fn register_dispatch_ok(registry: &mut HostFunctionRegistry) -> vm::VmResult<()> {
        add_observed_count(&DISPATCH_CALLBACKS);
        register_flow_exact(registry)
    }

    #[test]
    fn file_runner_dispatcher_register_failure_propagates_unchanged() {
        let source_path = temp_cli_path("dispatch-guest", "rss");
        std::fs::write(&source_path, exact_guest_source()).expect("dispatch guest should write");
        let source_arg = source_path.display().to_string();
        let runtime = file_runner_runtime();
        set_observed_sink(i64::MIN);
        set_observed_count(&DISPATCH_CALLBACKS, 0);

        let error = run_main_with_args(
            &runtime,
            &[s(&source_arg)],
            CliHostBinding::FileRunner(register_dispatch_fail),
        )
        .expect_err("callback failure must propagate through the file runner");
        let expected = VmError::HostError("callback refused".to_string()).to_string();
        assert_eq!(
            error.to_string(),
            expected,
            "callback error must propagate unchanged"
        );
        assert_eq!(
            observed_count(&DISPATCH_CALLBACKS),
            1,
            "the file runner must call the register callback exactly once"
        );
        assert_eq!(
            observed_sink(),
            i64::MIN,
            "a callback failure must not execute the guest side effect"
        );

        run_main_with_args(
            &runtime,
            &[s(&source_arg)],
            CliHostBinding::FileRunner(register_dispatch_ok),
        )
        .expect("the same guest source must run when register succeeds");
        assert_eq!(
            observed_count(&DISPATCH_CALLBACKS),
            2,
            "the success control must call register exactly once more"
        );
        assert_eq!(
            observed_sink(),
            42,
            "the success control must observe the guest side effect"
        );
        std::fs::remove_file(&source_path).expect("dispatch guest cleanup");
    }

    #[test]
    fn file_runner_binder_binds_exact_catalog_import_through_register() {
        let program = compile_exact_fixture();
        assert_eq!(program.imports.len(), 2);
        assert!(
            program.host_import_schemas().iter().all(Option::is_some),
            "compiled catalog imports should retain their full schemas"
        );
        let imports = program.imports.clone();

        let mut legacy_vm = Vm::new(program.clone());
        let legacy_error = register_imports(&mut legacy_vm, &imports)
            .expect_err("schema-less legacy binding must not resolve an exact import");
        assert!(
            legacy_error
                .to_string()
                .contains("unbound host import 'acme::triple'"),
            "unexpected legacy binding error: {legacy_error}"
        );

        let mut vm = Vm::new(program);
        set_observed_sink(i64::MIN);
        bind_file_runner_imports(&mut vm, &imports, register_flow_exact)
            .expect("file runner binder should bind the exact registry entries");
        assert_eq!(
            vm.run().expect("exact host call should run"),
            VmStatus::Halted
        );
        assert_eq!(
            observed_sink(),
            42,
            "the guest should observe the adapter return value"
        );
    }

    #[test]
    fn file_runner_binder_rejects_schema_less_or_wrong_fingerprint_entries() {
        let mut schema_less = compile_exact_fixture();
        schema_less.host_import_schemas.clear();
        let imports = schema_less.imports.clone();
        let mut vm = Vm::new(schema_less);
        let error = bind_file_runner_imports(&mut vm, &imports, register_flow_exact)
            .expect_err("exact registry entries require the full import schema");
        assert!(
            error
                .to_string()
                .contains("full schema and fingerprint are required"),
            "unexpected schema-less error: {error}"
        );

        let program = compile_exact_fixture();
        let imports = program.imports.clone();
        let mut vm = Vm::new(program);
        let error =
            bind_file_runner_imports(&mut vm, &imports, register_flow_wrong_triple_fingerprint)
                .expect_err("a mismatched catalog fingerprint must not bind");
        assert!(
            error
                .to_string()
                .contains("unbound host import 'acme::triple'"),
            "unexpected wrong-fingerprint error: {error}"
        );
    }

    #[test]
    fn file_runner_binder_binds_legacy_and_exact_imports_together() {
        let mut code = vm::BytecodeBuilder::new();
        code.ldc(0);
        code.call(0, 1);
        code.ldc(1);
        code.call(1, 1);
        code.ret();
        let program = Program::with_imports_and_debug(
            vec![Value::Int(7), Value::Int(14)],
            code.finish(),
            vec![
                HostImport {
                    name: "echo".to_string(),
                    arity: 1,
                    return_type: ValueType::Unknown,
                },
                HostImport {
                    name: "acme::triple".to_string(),
                    arity: 1,
                    return_type: ValueType::Int,
                },
            ],
            None,
        )
        .with_optional_host_import_schemas(vec![None, Some(exact_schema("acme::triple"))]);
        let imports = program.imports.clone();

        let mut vm = Vm::new(program);
        bind_file_runner_imports(&mut vm, &imports, register_triple)
            .expect("mixed legacy and exact imports should bind");
        assert_eq!(vm.run().expect("mixed guest should run"), VmStatus::Halted);
        assert_eq!(vm.stack(), &[Value::Int(7), Value::Int(42)]);
    }

    #[test]
    fn file_runner_binder_skips_register_for_empty_imports() {
        let program = Program::new(
            vec![Value::Int(2)],
            vec![OpCode::Ldc as u8, 0, 0, 0, 0, OpCode::Ret as u8],
        );
        let mut vm = Vm::new(program);
        bind_file_runner_imports(&mut vm, &[], register_for_empty)
            .expect("empty imports should early-return");
        assert_eq!(
            observed_count(&EMPTY_CALLBACKS),
            0,
            "empty imports must not call the host callback"
        );
        assert_eq!(vm.bound_function_count(), 0);
        assert_eq!(vm.run().expect("guest should run"), VmStatus::Halted);
        assert_eq!(vm.stack(), &[Value::Int(2)]);
    }

    #[test]
    fn file_runner_binder_rejects_http_import_before_register() {
        let program = Program::with_imports_and_debug(
            vec![],
            vec![OpCode::Ret as u8],
            vec![HostImport {
                name: "http::get".to_string(),
                arity: 1,
                return_type: ValueType::Unknown,
            }],
            None,
        );
        let imports = program.imports.clone();
        let mut vm = Vm::new(program);
        let error = bind_file_runner_imports(&mut vm, &imports, register_for_http)
            .expect_err("http imports need the pd-edge runtime context");
        assert!(
            error
                .to_string()
                .contains("requires pd-edge runtime context"),
            "unexpected http rejection: {error}"
        );
        assert_eq!(
            observed_count(&HTTP_CALLBACKS),
            0,
            "http rejection must happen before the host callback"
        );
    }

    #[test]
    fn file_runner_binder_does_not_run_guest_when_register_fails() {
        let mut code = vm::BytecodeBuilder::new();
        code.call(0, 0);
        code.ret();
        let program = Program::with_imports_and_debug(
            vec![],
            code.finish(),
            vec![HostImport {
                name: "acme::mark".to_string(),
                arity: 0,
                return_type: ValueType::Unknown,
            }],
            None,
        )
        .with_host_import_schemas(vec![exact_schema("acme::mark")])
        .expect("mark schema should align");
        let imports = program.imports.clone();

        let mut vm = Vm::new(program);
        let error = bind_file_runner_imports(&mut vm, &imports, failing_register)
            .expect_err("callback failure must abort binding");
        assert!(
            error.to_string().contains("callback refused"),
            "unexpected callback failure: {error}"
        );
        assert_eq!(
            observed_count(&MARK_CALLS),
            0,
            "guest must not execute after a callback failure"
        );
    }

    #[cfg(all(
        feature = "cranelift-jit",
        any(
            all(
                target_arch = "x86_64",
                any(target_os = "windows", all(unix, not(target_os = "macos")))
            ),
            all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
        )
    ))]
    fn file_runner_standalone_aot_positive_coverage() {
        let mut builder_vm = Vm::new(compile_exact_fixture());
        builder_vm
            .compile_aot()
            .expect("aot compile should succeed");
        let artifact = builder_vm
            .encode_aot_artifact()
            .expect("aot artifact should encode");
        let artifact_path = temp_cli_path("standalone-aot", "pat");
        std::fs::write(&artifact_path, artifact).expect("aot artifact should write");

        run_main_with_args(
            &file_runner_runtime(),
            &[s("--aot-load"), artifact_path.display().to_string()],
            CliHostBinding::FileRunner(register_for_aot),
        )
        .expect("standalone aot load should bind and run through the callback");

        assert_eq!(
            observed_count(&AOT_CALLBACKS),
            1,
            "standalone aot load must call the host callback exactly once"
        );
        std::fs::remove_file(&artifact_path).expect("aot artifact cleanup");
    }

    #[test]
    fn file_runner_standalone_aot_load_binds_through_register() {
        #[cfg(not(all(
            feature = "cranelift-jit",
            any(
                all(
                    target_arch = "x86_64",
                    any(target_os = "windows", all(unix, not(target_os = "macos")))
                ),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            )
        )))]
        {
            eprintln!(
                "skip: native AOT positive coverage requires feature cranelift-jit and a supported platform (x86_64 windows or non-macOS unix, or aarch64 linux/macos)"
            );
            return;
        }

        #[cfg(all(
            feature = "cranelift-jit",
            any(
                all(
                    target_arch = "x86_64",
                    any(target_os = "windows", all(unix, not(target_os = "macos")))
                ),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            )
        ))]
        file_runner_standalone_aot_positive_coverage();
    }

    #[test]
    fn file_runner_record_mode_binds_through_register() {
        let source_path = temp_cli_path("record-source", "rss");
        let record_path = temp_cli_path("record-output", "pdr");
        std::fs::write(
            &source_path,
            "use acme;\nlet value = acme::triple(14);\nacme::sink(value);\n",
        )
        .expect("record fixture should write");

        run_main_with_args(
            &file_runner_runtime(),
            &[
                s("--record"),
                record_path.display().to_string(),
                source_path.display().to_string(),
            ],
            CliHostBinding::FileRunner(register_for_record),
        )
        .expect("record mode should bind and run through the callback");

        assert_eq!(
            observed_count(&RECORD_CALLBACKS),
            1,
            "record mode must call the host callback exactly once"
        );
        assert!(
            std::fs::metadata(&record_path)
                .expect("recording should exist")
                .len()
                > 0,
            "recording output should not be empty"
        );
        std::fs::remove_file(&source_path).expect("record fixture cleanup");
        std::fs::remove_file(&record_path).expect("recording cleanup");
    }

    #[test]
    fn parse_cli_defaults() {
        let cfg = parse_cli_args(&[]).expect("parse should succeed");
        assert!(cfg.repl);
        assert!(!cfg.debug);
        assert!(!cfg.version);
        assert!(cfg.tcp_addr.is_none());
        assert!(cfg.stop_on_entry);
        assert!(!cfg.aot);
        assert!(!cfg.aot_dump);
        assert!(cfg.aot_save_path.is_none());
        assert!(cfg.aot_load_path.is_none());
        assert!(!cfg.jit_dump);
        assert!(cfg.jit_dump_show_machine_code);
        assert!(cfg.jit_hot_loop_threshold.is_none());
        assert!(cfg.max_call_depth.is_none());
        assert!(cfg.fuel.is_none());
        assert!(cfg.epoch_deadline.is_none());
        assert!(cfg.source.is_none());
        assert!(cfg.epoch_check_interval.is_none());
        assert!(cfg.emit_vmbc_path.is_none());
        assert!(cfg.disasm_vmbc_path.is_none());
        assert!(!cfg.show_source);
        assert!(!cfg.fmt);
        assert!(!cfg.fmt_check);
    }

    #[test]
    fn parse_cli_version_flag() {
        let cfg = parse_cli_args(&[s("--version")]).expect("parse should succeed");
        assert!(cfg.version);
        assert!(!cfg.repl);
    }

    #[test]
    fn parse_cli_version_short_flag() {
        let cfg = parse_cli_args(&[s("-V")]).expect("parse should succeed");
        assert!(cfg.version);
        assert!(!cfg.repl);
    }

    #[test]
    fn parse_cli_debug_with_source_and_tcp() {
        let cfg = parse_cli_args(&[
            s("--debug"),
            s("--tcp"),
            s("127.0.0.1:9002"),
            s("examples/example.lua"),
        ])
        .expect("parse should succeed");
        assert!(cfg.debug);
        assert_eq!(cfg.tcp_addr.as_deref(), Some("127.0.0.1:9002"));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.lua"));
    }

    #[test]
    fn parse_cli_legacy_debug_command() {
        let cfg =
            parse_cli_args(&[s("debug"), s("examples/example.rss")]).expect("parse should succeed");
        assert!(cfg.debug);
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_rejects_multiple_sources() {
        let err = parse_cli_args(&[s("a.rss"), s("b.rss")]).expect_err("parse should fail");
        assert!(err.contains("multiple source paths"));
    }

    #[test]
    fn parse_cli_jit_flags() {
        let cfg = parse_cli_args(&[
            s("--jit-hot-loop"),
            s("2"),
            s("--jit-dump"),
            s("--jit-dump-no-code"),
            s("examples/example.rss"),
        ])
        .expect("parse should succeed");
        assert_eq!(cfg.jit_hot_loop_threshold, Some(2));
        assert!(cfg.jit_dump);
        assert!(!cfg.jit_dump_show_machine_code);
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_aot_flags() {
        let cfg = parse_cli_args(&[
            s("--aot"),
            s("--aot-dump"),
            s("--aot-save"),
            s("out/program.pat"),
            s("examples/example.rss"),
        ])
        .expect("parse should succeed");
        assert!(cfg.aot);
        assert!(cfg.aot_dump);
        assert_eq!(cfg.aot_save_path.as_deref(), Some("out/program.pat"));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_aot_load_without_source_path() {
        let cfg =
            parse_cli_args(&[s("--aot-load"), s("out/program.pat")]).expect("parse should succeed");
        assert_eq!(cfg.aot_load_path.as_deref(), Some("out/program.pat"));
        assert!(cfg.source.is_none());
    }

    #[test]
    fn parse_cli_rejects_aot_and_load_together() {
        let err = parse_cli_args(&[
            s("--aot"),
            s("--aot-load"),
            s("out/program.pat"),
            s("examples/example.rss"),
        ])
        .expect_err("parse should fail");
        assert!(err.contains("mutually exclusive"));
    }

    #[test]
    fn parse_cli_debug_rejects_aot_runtime_flags() {
        let err = parse_cli_args(&[s("--debug"), s("--aot"), s("examples/example.rss")])
            .expect_err("parse should fail");
        assert!(err.contains("debug mode"));
    }

    #[test]
    fn parse_cli_dump_jit_alias() {
        let cfg = parse_cli_args(&[s("--dump-jit"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert!(cfg.jit_dump);
        assert!(cfg.jit_dump_show_machine_code);
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_jit_dump_no_code_requires_dump_flag() {
        let err = parse_cli_args(&[s("--jit-dump-no-code"), s("examples/example.rss")])
            .expect_err("parse should fail");
        assert!(err.contains("requires --jit-dump or --dump-jit"));
    }

    #[test]
    fn parse_cli_fuel_flag() {
        let cfg = parse_cli_args(&[s("--fuel"), s("123"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert_eq!(cfg.fuel, Some(123));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_max_call_depth_flag() {
        let cfg = parse_cli_args(&[s("--max-call-depth"), s("3"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert_eq!(cfg.max_call_depth, Some(3));

        let equals = parse_cli_args(&[s("--max-call-depth=4"), s("examples/example.rss")])
            .expect("equals form should parse");
        assert_eq!(equals.max_call_depth, Some(4));

        assert_eq!(
            parse_cli_args(&[s("--max-call-depth"), s("0"), s("examples/example.rss"),]),
            Err("--max-call-depth must be greater than zero".to_string())
        );
    }

    #[test]
    fn parse_cli_fuel_requires_value() {
        let err = parse_cli_args(&[s("--fuel")]).expect_err("parse should fail");
        assert!(err.contains("missing value for --fuel"));
    }

    #[test]
    fn parse_cli_epoch_deadline_flag() {
        let cfg = parse_cli_args(&[s("--epoch-deadline"), s("3"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert_eq!(cfg.epoch_deadline, Some(3));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_rejects_fuel_and_epoch_deadline_together() {
        let err = parse_cli_args(&[
            s("--fuel"),
            s("10"),
            s("--epoch-deadline"),
            s("3"),
            s("examples/example.rss"),
        ])
        .expect_err("parse should fail");
        assert!(err.contains("mutually exclusive"));
    }

    #[test]
    fn parse_cli_emit_vmbc_path() {
        let cfg = parse_cli_args(&[
            s("--emit-vmbc"),
            s("out/program.vmbc"),
            s("examples/example.rss"),
        ])
        .expect("parse should succeed");
        assert_eq!(cfg.emit_vmbc_path.as_deref(), Some("out/program.vmbc"));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_emit_vmbc_requires_path() {
        let err = parse_cli_args(&[s("--emit-vmbc")]).expect_err("parse should fail");
        assert!(err.contains("missing value for --emit-vmbc"));
    }

    #[test]
    fn parse_cli_disasm_vmbc_path() {
        let cfg = parse_cli_args(&[
            s("--disasm-vmbc"),
            s("out/program.vmbc"),
            s("--show-source"),
        ])
        .expect("parse should succeed");
        assert_eq!(cfg.disasm_vmbc_path.as_deref(), Some("out/program.vmbc"));
        assert!(cfg.show_source);
    }

    #[test]
    fn parse_cli_disasm_requires_path() {
        let err = parse_cli_args(&[s("--disasm-vmbc")]).expect_err("parse should fail");
        assert!(err.contains("missing value for --disasm-vmbc"));
    }

    #[test]
    fn parse_cli_show_source_requires_disasm() {
        let err = parse_cli_args(&[s("--show-source")]).expect_err("parse should fail");
        assert!(err.contains("requires --disasm-vmbc"));
    }

    #[test]
    fn parse_cli_disasm_rejects_source_path() {
        let err = parse_cli_args(&[
            s("--disasm-vmbc"),
            s("program.vmbc"),
            s("examples/example.rss"),
        ])
        .expect_err("parse should fail");
        assert!(err.contains("does not accept a source path"));
    }

    #[test]
    fn parse_cli_record_path() {
        let cfg = parse_cli_args(&[s("--record"), s("out/run.pdr"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert_eq!(cfg.record_path.as_deref(), Some("out/run.pdr"));
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_view_record_path() {
        let cfg =
            parse_cli_args(&[s("--view-record"), s("out/run.pdr")]).expect("parse should succeed");
        assert_eq!(cfg.view_recording_path.as_deref(), Some("out/run.pdr"));
        assert!(cfg.source.is_none());
    }

    #[test]
    fn parse_cli_view_record_rejects_fuel() {
        let err = parse_cli_args(&[s("--view-record"), s("out/run.pdr"), s("--fuel"), s("10")])
            .expect_err("parse should fail");
        assert!(err.contains("view-record mode"));
    }

    #[test]
    fn parse_cli_record_rejects_debug() {
        let err = parse_cli_args(&[s("--record"), s("run.pdr"), s("--debug")])
            .expect_err("parse should fail");
        assert!(err.contains("record mode"));
    }

    #[test]
    fn parse_cli_repl_flag() {
        let cfg = parse_cli_args(&[s("--repl")]).expect("parse should succeed");
        assert!(cfg.repl);
    }

    #[test]
    fn parse_cli_fmt_command() {
        let cfg =
            parse_cli_args(&[s("fmt"), s("examples/example.rss")]).expect("parse should succeed");
        assert!(cfg.fmt);
        assert!(!cfg.fmt_check);
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_fmt_check_flag() {
        let cfg = parse_cli_args(&[s("fmt"), s("--check"), s("examples/example.rss")])
            .expect("parse should succeed");
        assert!(cfg.fmt);
        assert!(cfg.fmt_check);
        assert_eq!(cfg.source.as_deref(), Some("examples/example.rss"));
    }

    #[test]
    fn parse_cli_fmt_requires_source_path() {
        let err = parse_cli_args(&[s("fmt")]).expect_err("parse should fail");
        assert!(err.contains("requires a source path"));
    }

    #[test]
    fn parse_cli_check_requires_fmt() {
        let err = parse_cli_args(&[s("--check"), s("examples/example.rss")])
            .expect_err("parse should fail");
        assert!(err.contains("requires fmt mode"));
    }

    #[test]
    fn parse_cli_fmt_rejects_debug_flag() {
        let err = parse_cli_args(&[s("fmt"), s("--debug"), s("examples/example.rss")])
            .expect_err("parse should fail");
        assert!(err.contains("fmt mode"));
    }

    #[test]
    fn parse_cli_repl_legacy_command() {
        let cfg = parse_cli_args(&[s("repl")]).expect("parse should succeed");
        assert!(cfg.repl);
    }

    #[test]
    fn parse_cli_repl_rejects_source_path() {
        let err = parse_cli_args(&[s("--repl"), s("examples/example.rss")])
            .expect_err("parse should fail");
        assert!(err.contains("does not accept a source path"));
    }

    #[test]
    fn parse_cli_repl_rejects_emit_vmbc() {
        let err = parse_cli_args(&[s("--repl"), s("--emit-vmbc"), s("out.vmbc")])
            .expect_err("parse should fail");
        assert!(err.contains("cannot be combined"));
    }

    #[test]
    fn parse_cli_repl_rejects_fuel() {
        let err =
            parse_cli_args(&[s("--repl"), s("--fuel"), s("10")]).expect_err("parse should fail");
        assert!(err.contains("cannot be combined"));
    }

    #[test]
    fn prepare_cli_aot_can_save_and_reload_artifact() {
        if !native_aot_supported() {
            return;
        }

        let program = Program::new(
            vec![Value::Int(9)],
            vec![OpCode::Ldc as u8, 0, 0, 0, 0, OpCode::Ret as u8],
        );
        let artifact_path = unique_artifact_path();

        let mut save_vm = Vm::new(program.clone());
        let save_cfg = CliConfig {
            aot_save_path: Some(artifact_path.display().to_string()),
            ..CliConfig::default()
        };
        prepare_aot_for_cli(&mut save_vm, &save_cfg).expect("aot save should succeed");
        assert!(save_vm.has_aot_program(), "save path should install aot");

        let mut load_vm = Vm::new(program);
        let load_cfg = CliConfig {
            aot_load_path: Some(artifact_path.display().to_string()),
            ..CliConfig::default()
        };
        prepare_aot_for_cli(&mut load_vm, &load_cfg).expect("aot load should succeed");
        assert!(load_vm.has_aot_program(), "load path should install aot");
        let status = load_vm.run().expect("loaded aot vm should run");
        assert_eq!(status, VmStatus::Halted);
        assert_eq!(load_vm.stack(), &[Value::Int(9)]);

        std::fs::remove_file(&artifact_path).expect("artifact cleanup should succeed");
    }

    #[test]
    fn standalone_cli_aot_load_without_source_uses_embedded_program() {
        if !native_aot_supported() {
            return;
        }

        let program = Program::new(
            vec![Value::Int(9)],
            vec![OpCode::Ldc as u8, 0, 0, 0, 0, OpCode::Ret as u8],
        )
        .with_local_count(5);
        let artifact_path = unique_artifact_path();

        let mut save_vm = Vm::new(program.clone());
        let save_cfg = CliConfig {
            aot_save_path: Some(artifact_path.display().to_string()),
            ..CliConfig::default()
        };
        prepare_aot_for_cli(&mut save_vm, &save_cfg).expect("aot save should succeed");

        let load_cfg = CliConfig {
            aot_load_path: Some(artifact_path.display().to_string()),
            ..CliConfig::default()
        };
        let mut loaded_vm = try_new_cli_vm_from_standalone_aot(&load_cfg, CliHostBinding::Legacy)
            .expect("standalone load should succeed")
            .expect("standalone load should create a vm");

        assert!(
            loaded_vm.has_aot_program(),
            "standalone load should install aot"
        );
        assert_eq!(loaded_vm.program().local_count, 5);

        let status = loaded_vm.run().expect("standalone aot vm should run");
        assert_eq!(status, VmStatus::Halted);
        assert_eq!(loaded_vm.stack(), &[Value::Int(9)]);

        std::fs::remove_file(&artifact_path).expect("artifact cleanup should succeed");
    }

    #[test]
    fn repl_compile_falls_back_to_expression_semicolon() {
        let compiled =
            super::compile_repl_snippet("1 + 2", &BTreeMap::new()).expect("compile should succeed");
        assert_eq!(compiled.compiled.locals, 0);
    }

    #[test]
    fn repl_compile_uses_persisted_locals() {
        let mut locals = BTreeMap::new();
        locals.insert(
            "x".to_string(),
            super::ReplSessionLocal {
                value: Value::Int(41),
                mutable: false,
                schema: Some(vm::compiler::TypeSchema::Int),
                optional: false,
                moved: false,
            },
        );
        let compiled =
            super::compile_repl_snippet("x + 1", &locals).expect("compile should succeed");
        assert!(compiled.compiled.locals >= 1);
    }

    #[test]
    fn repl_session_persists_locals_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let x = 41;");
        assert_eq!(
            session.locals.get("x").map(|local| &local.value),
            Some(&Value::Int(41))
        );

        let vm = run_repl_snippet_and_sync(&mut session, "x + 1");
        assert_eq!(vm.stack().last(), Some(&Value::Int(42)));
    }

    #[test]
    fn repl_session_invalidates_program_owned_callable_locals() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(
            &mut session,
            "fn answer() -> int { 42 } let callback = answer; let callbacks = [callback];",
        );
        assert!(!session.locals.contains_key("callback"));
        assert!(!session.locals.contains_key("callbacks"));
    }

    #[test]
    fn repl_session_preserves_move_state_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let a = \"payload\";");
        let _ = run_repl_snippet_and_sync(&mut session, "let b = a;");

        assert_eq!(session.locals.get("a").map(|local| local.moved), Some(true));
        assert_eq!(
            session.locals.get("b").map(|local| &local.value),
            Some(&Value::string("payload"))
        );
        match super::compile_repl_snippet("a", &session.locals) {
            Err(vm::SourceError::Parse(parse)) => {
                assert_eq!(parse.code.as_deref(), Some("E_LOCAL_MOVED"));
            }
            Err(other) => panic!("expected moved-local parse error, got {other}"),
            Ok(_) => panic!("expected moved-local parse error, got successful compile"),
        }
    }

    #[test]
    fn repl_session_preserves_optional_string_move_state() {
        let mut session = super::ReplSession::default();
        let _ =
            run_repl_snippet_and_sync(&mut session, "let a: Option<string> = Some(\"payload\");");
        let _ = run_repl_snippet_and_sync(&mut session, "let b = a;");

        assert_eq!(session.locals.get("a").map(|local| local.moved), Some(true));
        assert_eq!(
            session.locals["a"].schema,
            Some(crate::TypeSchema::Option(Box::new(
                crate::TypeSchema::String
            )))
        );
        assert!(!session.locals["a"].optional);
        match super::compile_repl_snippet("a", &session.locals) {
            Err(vm::SourceError::Parse(parse)) => {
                assert_eq!(parse.code.as_deref(), Some("E_LOCAL_MOVED"));
            }
            Err(other) => panic!("expected moved-local parse error, got {other}"),
            Ok(_) => panic!("expected moved-local parse error, got successful compile"),
        }
    }

    #[test]
    fn repl_session_marks_copy_types_moved_after_binding() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let a = 1;");
        let _ = run_repl_snippet_and_sync(&mut session, "let b = a;");

        assert_eq!(session.locals.get("a").map(|local| local.moved), Some(true));
        match super::compile_repl_snippet("a", &session.locals) {
            Err(vm::SourceError::Parse(parse)) => {
                assert_eq!(parse.code.as_deref(), Some("E_LOCAL_MOVED"));
            }
            Err(other) => panic!("expected moved-local parse error, got {other}"),
            Ok(_) => panic!("expected moved-local parse error, got successful compile"),
        }
    }

    #[test]
    fn repl_session_marks_all_value_types_moved_after_binding() {
        let cases = [
            ("unit", "let a = ();"),
            ("int", "let a = 1;"),
            ("float", "let a = 1.5;"),
            ("bool", "let a = true;"),
            ("string", "let a = \"payload\";"),
            ("bytes", "use bytes; let a = bytes::from_hex(\"00ff\");"),
            ("array", "let a = [1, 2];"),
            ("map", "let a = { key: 1 };"),
        ];

        for (value_type, initializer) in cases {
            let mut session = super::ReplSession::default();
            let _ = run_repl_snippet_and_sync(&mut session, initializer);
            let _ = run_repl_snippet_and_sync(&mut session, "let b = a;");

            assert_eq!(
                session.locals.get("a").map(|local| local.moved),
                Some(true),
                "expected {value_type} local to be moved after rebinding"
            );
            match super::compile_repl_snippet("a", &session.locals) {
                Err(vm::SourceError::Parse(parse)) => {
                    assert_eq!(
                        parse.code.as_deref(),
                        Some("E_LOCAL_MOVED"),
                        "expected {value_type} local to reject a later use"
                    );
                }
                Err(other) => {
                    panic!("expected moved-local parse error for {value_type}, got {other}")
                }
                Ok(_) => panic!("expected {value_type} local to reject a later use"),
            }
        }
    }

    #[test]
    fn repl_session_restores_rebound_copy_local_after_reassignment() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let mut a = 1;");
        let _ = run_repl_snippet_and_sync(&mut session, "let b = a; a = 2;");
        let vm = run_repl_snippet_and_sync(&mut session, "a");

        assert_eq!(vm.stack().last(), Some(&Value::Int(2)));
        assert_eq!(
            session.locals.get("a").map(|local| local.moved),
            Some(false)
        );
    }

    #[test]
    fn repl_session_persists_mutable_locals_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let mut x = 1;");
        assert_eq!(
            session.locals.get("x").map(|local| local.mutable),
            Some(true)
        );

        let _ = run_repl_snippet_and_sync(&mut session, "x = x + 1;");
        let vm = run_repl_snippet_and_sync(&mut session, "x");
        assert_eq!(vm.stack().last(), Some(&Value::Int(2)));
    }

    #[test]
    fn repl_session_persists_null_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let x = ();");
        let local = session.locals.get("x").expect("unit binding");
        assert_eq!(local.value, Value::Null);
        assert_eq!(local.schema, Some(crate::TypeSchema::Unit));
        assert!(!local.optional);
        assert_eq!(
            super::format_repl_result(&local.value, local.schema.as_ref()),
            "()"
        );

        let vm = run_repl_snippet_and_sync(&mut session, "x");
        assert_eq!(vm.stack().last(), Some(&Value::Null));
        assert_eq!(session.locals["x"].schema, Some(crate::TypeSchema::Unit));
    }

    #[test]
    fn repl_session_persists_option_none_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let x: Option<int> = None;");
        let local = session.locals.get("x").expect("option binding");
        assert_eq!(local.value, crate::option::none_carrier());
        assert_eq!(
            local.schema,
            Some(crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)))
        );
        assert!(!local.optional);
        assert_eq!(
            super::format_repl_result(&local.value, local.schema.as_ref()),
            "None"
        );

        let vm = run_repl_snippet_and_sync(&mut session, "x");
        assert_eq!(vm.stack().last(), Some(&crate::option::none_carrier()));
        assert_eq!(
            session.locals["x"].schema,
            Some(crate::TypeSchema::Option(Box::new(crate::TypeSchema::Int)))
        );
        assert!(!session.locals["x"].optional);
    }

    #[test]
    fn repl_session_persists_float_between_entries() {
        let mut session = super::ReplSession::default();
        let _ = run_repl_snippet_and_sync(&mut session, "let x = 1.5;");
        assert_eq!(
            session.locals.get("x").map(|local| &local.value),
            Some(&Value::Float(1.5))
        );

        let vm = run_repl_snippet_and_sync(&mut session, "x + 0.5");
        assert_eq!(vm.stack().last(), Some(&Value::Float(2.0)));
    }

    #[test]
    fn repl_compile_remaps_parse_error_line_numbers() {
        let mut locals = BTreeMap::new();
        locals.insert(
            "x".to_string(),
            super::ReplSessionLocal {
                value: Value::Int(1),
                mutable: false,
                schema: Some(vm::compiler::TypeSchema::Int),
                optional: false,
                moved: false,
            },
        );
        match super::compile_repl_snippet("let y = ;", &locals) {
            Err(vm::SourceError::Parse(parse)) => assert_eq!(parse.line, 1),
            Err(other) => panic!("expected parse error, got {other}"),
            Ok(_) => panic!("expected parse error, got successful compile"),
        }
    }

    #[test]
    fn repl_input_complete_for_balanced_match_block() {
        let input = "let b = match a {\n    Some(String) => 2,\n    _ => 3,\n};";
        assert!(super::is_repl_input_complete(input));
    }

    #[test]
    fn repl_input_incomplete_for_open_brace() {
        assert!(!super::is_repl_input_complete("let b = match a {"));
    }

    #[test]
    fn repl_input_incomplete_for_unclosed_string() {
        assert!(!super::is_repl_input_complete("let s = \"hello"));
    }

    #[test]
    fn repl_input_incomplete_for_unclosed_block_comment() {
        assert!(!super::is_repl_input_complete("let a = 1; /* comment"));
    }

    #[test]
    fn repl_input_ignores_comment_delimiters() {
        assert!(super::is_repl_input_complete("// {\nlet a = 1;"));
    }

    #[test]
    fn repl_input_incomplete_for_trailing_operator() {
        assert!(!super::is_repl_input_complete("let a = 1 +"));
    }

    fn cli_diagnostic_root(prefix: &str) -> std::path::PathBuf {
        let unique = format!(
            "{prefix}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock should be valid")
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root).expect("cli diagnostic root should be created");
        root.canonicalize().unwrap_or(root)
    }

    #[test]
    fn cli_nested_module_parse_error_renders_nested_source_frame() {
        let root = cli_diagnostic_root("pd-vm-cli-nested-parse-diag");
        let main_path = root.join("main.rss");
        let nested_path = root.join("nested.rss");
        std::fs::write(&main_path, "use self::nested as nested;\nnested::run();\n")
            .expect("main fixture should write");
        std::fs::write(&nested_path, "pub fn run( {\n").expect("nested fixture should write");

        let error = match vm::compile_source_file_with_options(
            &main_path,
            vm::CompileSourceFileOptions::default(),
        ) {
            Ok(_) => panic!("nested parse error fixture should fail"),
            Err(error) => error,
        };
        let rendered = super::render_source_path_error(&main_path, &error);

        // The rendered frame must belong to the nested source: its path, its
        // line text, and an underline, not the root file.
        assert!(
            rendered.contains(&nested_path.display().to_string()),
            "rendered diagnostic should name the nested path: {rendered}"
        );
        assert!(
            rendered.contains("pub fn run( {"),
            "rendered diagnostic should show the nested source line: {rendered}"
        );
        assert!(
            rendered.contains('^'),
            "rendered diagnostic should underline the nested source: {rendered}"
        );
        assert!(
            !rendered.contains("use self::nested as nested;"),
            "rendered diagnostic should not show the root source frame: {rendered}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_nested_strict_type_error_renders_nested_source_frame() {
        let root = cli_diagnostic_root("pd-vm-cli-nested-strict-diag");
        let main_path = root.join("main.rss");
        let nested_path = root.join("nested.rss");
        std::fs::write(&main_path, "use self::nested as nested;\nnested::run();\n")
            .expect("main fixture should write");
        std::fs::write(&nested_path, "pub fn run() -> unknown { 1 }\n")
            .expect("nested fixture should write");

        let error = match vm::compile_source_file_with_options(
            &main_path,
            vm::CompileSourceFileOptions::default(),
        ) {
            Ok(_) => panic!("strict nested fixture should fail"),
            Err(error) => error,
        };
        let rendered = super::render_source_path_error(&main_path, &error);

        assert!(
            rendered.contains(&nested_path.display().to_string()),
            "rendered diagnostic should name the nested path: {rendered}"
        );
        assert!(
            rendered.contains("pub fn run() -> unknown { 1 }"),
            "rendered diagnostic should show the nested source line: {rendered}"
        );
        assert!(
            rendered.contains('^'),
            "rendered diagnostic should underline the nested source: {rendered}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn render_source_error_uses_source_override_for_virtual_paths() {
        let virtual_path = std::path::Path::new("__pd_vm_inmemory__/main.rss");
        let error = vm::SourceError::Parse(vm::ParseError::at_line(2, "boom"));
        let rendered = super::render_source_error_at_path(
            virtual_path,
            Some("line one\nline two target\nline three"),
            &error,
        );

        assert!(
            rendered.contains("__pd_vm_inmemory__/main.rss"),
            "rendered diagnostic should name the virtual path: {rendered}"
        );
        assert!(
            rendered.contains("line two target"),
            "rendered diagnostic should show the override source line: {rendered}"
        );
        assert!(
            rendered.contains('^'),
            "rendered diagnostic should underline the override source: {rendered}"
        );
    }
}
