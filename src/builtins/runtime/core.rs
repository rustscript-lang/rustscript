use super::typed::{
    VmArrayHandle, VmArrayRef, VmBytesHandle, VmBytesRef, VmMapHandle, VmMapRef, VmStringRef,
    VmValueOwned, VmValueRef, take_arg,
};
use super::{AnyValue, NumberValue, UnknownValue, VmArray, VmBytes, VmMap, arg, return_one};
use crate::bytecode::{SharedArray, SharedMap};
use crate::vm::{CallReturn, Value, VmError, VmResult};
use pd_host_function::pd_host_function;
use rt_format::{Format, FormatArgument, NoNamedArguments, ParsedFormat, Specifier};
use std::sync::Arc;

/// Bind a callable prototype to an owned capture array.
#[allow(dead_code)]
#[pd_host_function(name = "__bind_callable")]
fn builtin_bind_callable_metadata(_prototype_id: i64, captures: VmArrayRef<'_>) -> VmArray {
    captures.to_vec()
}

/// Detach a moved local slot from any shared capture cell.
#[allow(dead_code)]
#[pd_host_function(name = "__detach_local")]
fn builtin_detach_local_metadata(_slot: i64) {}

/// Convert a generic number into a checked signed integer.
///
/// Metadata-only: no other runtime builtin dispatches through this adapter.
#[allow(dead_code)]
#[pd_host_function(name = "__checked_int_from_number")]
fn builtin_checked_int_from_number_metadata(number: NumberValue) -> VmResult<i64> {
    checked_number_to_int(number)
}

/// Convert a VM number into a signed integer without an `f64` round trip.
///
/// A tagged `Int` is already the exact value, so it is returned unchanged.
/// A `Float` is accepted only when it is finite, inside the half-open
/// `[-2^63, 2^63)` range, and exactly representable as an `i64`. Any other
/// float fails with the same host-error payload as a failed `assert`.
fn checked_number_to_int(number: NumberValue) -> VmResult<i64> {
    match number {
        NumberValue::Int(value) => Ok(value),
        NumberValue::Float(value) => {
            // `i64::MAX as f64` rounds up to exactly 2^63, one past the largest
            // representable integer, so the accepted upper bound is strict.
            if !value.is_finite() || value < i64::MIN as f64 || value >= i64::MAX as f64 {
                return Err(checked_int_assertion_failure());
            }
            let converted = value as i64;
            if converted as f64 != value {
                return Err(checked_int_assertion_failure());
            }
            Ok(converted)
        }
    }
}

fn checked_int_assertion_failure() -> VmError {
    VmError::HostError("assertion failed".to_string())
}

pub(super) fn builtin_checked_int_from_number(args: &[Value]) -> VmResult<CallReturn> {
    let number = arg::<NumberValue>(args, 0, "number")?;
    checked_number_to_int(number).map(return_one)
}

/// Return the length of a string, array, or map.
#[pd_host_function(name = "len")]
pub(super) fn builtin_len_string_impl(text: VmStringRef<'_>) -> i64 {
    text.chars().count() as i64
}

/// Return the length of an array.
#[pd_host_function(name = "len")]
pub(super) fn builtin_len_array_impl(items: VmArrayRef<'_>) -> i64 {
    items.len() as i64
}

/// Return the length of a byte sequence.
#[pd_host_function(name = "len")]
pub(super) fn builtin_len_bytes_impl(items: VmBytesRef<'_>) -> i64 {
    items.len() as i64
}

/// Return the number of entries in a map.
#[pd_host_function(name = "len")]
pub(super) fn builtin_len_map_impl(entries: VmMapRef<'_>) -> i64 {
    entries.len() as i64
}

pub(super) fn builtin_len(args: &[Value]) -> VmResult<CallReturn> {
    let value = arg::<&Value>(args, 0, "len value")?;
    match value {
        Value::String(text) => Ok(return_one(builtin_len_string_impl(text.as_str()))),
        Value::Bytes(values) => Ok(return_one(values.len())),
        Value::Array(values) => Ok(return_one(values.len())),
        Value::Map(entries) => Ok(return_one(entries.len())),
        _ => Err(VmError::TypeMismatch("string/bytes/array/map")),
    }
}

fn slice_bounds(start: i64, length: i64) -> VmResult<Option<(usize, usize)>> {
    if start < 0 || length <= 0 {
        return Ok(None);
    }
    let start = usize::try_from(start).map_err(|_| {
        VmError::HostError("slice start overflow while converting to usize".to_string())
    })?;
    let length = usize::try_from(length).map_err(|_| {
        VmError::HostError("slice length overflow while converting to usize".to_string())
    })?;
    Ok(Some((start, length)))
}

/// Slice a string from the given start and length.
#[pd_host_function(name = "slice")]
pub(super) fn builtin_slice_string_impl(
    text: VmStringRef<'_>,
    start: i64,
    length: i64,
) -> VmResult<String> {
    let Some((start, length)) = slice_bounds(start, length)? else {
        return Ok(String::new());
    };
    Ok(text.chars().skip(start).take(length).collect::<String>())
}

/// Slice an array from the given start and length.
#[pd_host_function(name = "slice")]
pub(super) fn builtin_slice_array_impl(
    items: VmArrayRef<'_>,
    start: i64,
    length: i64,
) -> VmResult<VmArray> {
    let Some((start, length)) = slice_bounds(start, length)? else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .skip(start)
        .take(length)
        .cloned()
        .collect::<Vec<_>>())
}

/// Slice bytes from the given start and length.
#[pd_host_function(name = "slice")]
pub(super) fn builtin_slice_bytes_impl(
    items: VmBytesRef<'_>,
    start: i64,
    length: i64,
) -> VmResult<VmBytes> {
    let Some((start, length)) = slice_bounds(start, length)? else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .skip(start)
        .take(length)
        .copied()
        .collect::<Vec<_>>())
}

pub(super) fn builtin_slice(args: &[Value]) -> VmResult<CallReturn> {
    let source = arg::<&Value>(args, 0, "slice source")?;
    let start = arg::<i64>(args, 1, "slice start")?;
    let length = arg::<i64>(args, 2, "slice length")?;
    match source {
        Value::String(text) => {
            builtin_slice_string_impl(text.as_str(), start, length).map(return_one)
        }
        Value::Array(values) => {
            let Some((start, length)) = slice_bounds(start, length)? else {
                return Ok(return_one(Vec::<Value>::new()));
            };
            Ok(return_one(
                values
                    .iter()
                    .skip(start)
                    .take(length)
                    .cloned()
                    .collect::<Vec<_>>(),
            ))
        }
        Value::Bytes(values) => {
            let Some((start, length)) = slice_bounds(start, length)? else {
                return Ok(return_one(Vec::<u8>::new()));
            };
            Ok(return_one(
                values
                    .iter()
                    .skip(start)
                    .take(length)
                    .copied()
                    .collect::<Vec<_>>(),
            ))
        }
        _ => Err(VmError::TypeMismatch("string/bytes/array")),
    }
}

/// Concatenate two strings.
#[pd_host_function(name = "concat")]
pub(super) fn builtin_concat_string_impl(left: VmStringRef<'_>, right: VmStringRef<'_>) -> String {
    let mut out = String::with_capacity(left.len() + right.len());
    out.push_str(left);
    out.push_str(right);
    out
}

/// Concatenate two arrays.
#[pd_host_function(name = "concat")]
pub(super) fn builtin_concat_array_impl(
    mut left: VmArrayHandle,
    right: VmArrayHandle,
) -> VmArrayHandle {
    Arc::make_mut(&mut left).extend(right.iter().cloned());
    left
}

/// Concatenate two byte sequences.
#[pd_host_function(name = "concat")]
pub(super) fn builtin_concat_bytes_impl(
    mut left: VmBytesHandle,
    right: VmBytesHandle,
) -> VmBytesHandle {
    Arc::make_mut(&mut left).extend(right.iter().copied());
    left
}

pub(super) fn builtin_concat(args: &[Value]) -> VmResult<CallReturn> {
    let left = arg::<&Value>(args, 0, "concat left")?;
    let right = arg::<&Value>(args, 1, "concat right")?;
    match (left, right) {
        (Value::String(left), Value::String(right)) => Ok(return_one(builtin_concat_string_impl(
            left.as_str(),
            right.as_str(),
        ))),
        (Value::Array(left), Value::Array(right)) => {
            let mut values = Vec::with_capacity(left.len() + right.len());
            values.extend(left.iter().cloned());
            values.extend(right.iter().cloned());
            Ok(return_one(values))
        }
        (Value::Bytes(left), Value::Bytes(right)) => {
            let mut values = Vec::with_capacity(left.len() + right.len());
            values.extend(left.iter().copied());
            values.extend(right.iter().copied());
            Ok(return_one(values))
        }
        _ => Err(VmError::TypeMismatch(
            "string/string or bytes/bytes or array/array",
        )),
    }
}

/// Create an empty array.
#[pd_host_function(name = "array_new")]
pub(super) fn builtin_array_new_impl() -> VmArray {
    Vec::new()
}

/// Append a value to an array and return the updated array.
#[pd_host_function(name = "array_push")]
pub(super) fn builtin_array_push_typed_impl(
    mut items: VmArrayHandle,
    value: VmValueOwned,
) -> VmArrayHandle {
    Arc::make_mut(&mut items).push(value);
    items
}

pub(crate) fn builtin_array_push_shared_impl(
    mut items: SharedArray,
    value: AnyValue,
) -> SharedArray {
    Arc::make_mut(&mut items).push(value);
    items
}

pub(crate) fn builtin_array_push_owned(items: Value, value: Value) -> VmResult<Value> {
    let items = match items {
        Value::Array(values) => values,
        _ => return Err(VmError::TypeMismatch("array")),
    };
    Ok(Value::Array(builtin_array_push_shared_impl(items, value)))
}

pub(super) fn builtin_array_push(args: &mut [Value]) -> VmResult<CallReturn> {
    let items = take_arg(args, 0, "array_push array")?;
    let value = take_arg(args, 1, "array_push value")?;
    builtin_array_push_owned(items, value).map(return_one)
}

/// Create an empty map.
#[pd_host_function(name = "map_new")]
pub(super) fn builtin_map_new_impl() -> VmMap {
    VmMap::new()
}

/// Read a string entry.
#[pd_host_function(name = "get")]
pub(super) fn builtin_get_string_impl(text: VmStringRef<'_>, index: i64) -> VmResult<String> {
    if index < 0 {
        return Err(VmError::HostError(
            "string index must be non-negative".to_string(),
        ));
    }
    let index = usize::try_from(index)
        .map_err(|_| VmError::HostError("string index overflow".to_string()))?;
    text.chars()
        .nth(index)
        .map(|ch| ch.to_string())
        .ok_or_else(|| VmError::HostError(format!("string index {index} out of bounds")))
}

/// Read an array element by index.
#[pd_host_function(name = "get")]
pub(super) fn builtin_get_array_impl(items: VmArrayRef<'_>, index: i64) -> VmResult<UnknownValue> {
    if index < 0 {
        return Err(VmError::HostError(
            "array index must be non-negative".to_string(),
        ));
    }
    let index = usize::try_from(index)
        .map_err(|_| VmError::HostError("array index overflow".to_string()))?;
    items
        .get(index)
        .cloned()
        .ok_or_else(|| VmError::HostError(format!("array index {index} out of bounds")))
}

/// Read a byte value by index.
#[pd_host_function(name = "get")]
pub(super) fn builtin_get_bytes_impl(items: VmBytesRef<'_>, index: i64) -> VmResult<i64> {
    if index < 0 {
        return Err(VmError::HostError(
            "bytes index must be non-negative".to_string(),
        ));
    }
    let index = usize::try_from(index)
        .map_err(|_| VmError::HostError("bytes index overflow".to_string()))?;
    items
        .get(index)
        .copied()
        .map(i64::from)
        .ok_or_else(|| VmError::HostError(format!("bytes index {index} out of bounds")))
}

/// Read a map value by key.
#[pd_host_function(name = "get")]
pub(super) fn builtin_get_map_impl(
    entries: VmMapRef<'_>,
    key: VmValueRef<'_>,
) -> VmResult<UnknownValue> {
    entries
        .get(key)
        .cloned()
        .ok_or_else(|| VmError::HostError("map key not found".to_string()))
}

/// Check whether an array contains a valid index.
#[pd_host_function(name = "has")]
pub(super) fn builtin_has_array_impl(items: VmArrayRef<'_>, index: i64) -> bool {
    if index < 0 {
        return false;
    }
    usize::try_from(index)
        .ok()
        .is_some_and(|index| index < items.len())
}

/// Check whether bytes contain a valid index.
#[pd_host_function(name = "has")]
pub(super) fn builtin_has_bytes_impl(items: VmBytesRef<'_>, index: i64) -> bool {
    if index < 0 {
        return false;
    }
    usize::try_from(index)
        .ok()
        .is_some_and(|index| index < items.len())
}

/// Check whether a map contains a key.
#[pd_host_function(name = "has")]
pub(super) fn builtin_has_map_impl(entries: VmMapRef<'_>, key: VmValueRef<'_>) -> bool {
    entries.get(key).is_some()
}

pub(super) fn builtin_has(args: &[Value]) -> VmResult<CallReturn> {
    let container = arg::<&Value>(args, 0, "has container")?;
    let key = arg::<&Value>(args, 1, "has key")?;
    match container {
        Value::Array(values) => {
            let index = key.as_int()?;
            let present = if index < 0 {
                false
            } else {
                usize::try_from(index)
                    .ok()
                    .is_some_and(|index| index < values.len())
            };
            Ok(return_one(present))
        }
        Value::Bytes(values) => {
            let index = key.as_int()?;
            let present = if index < 0 {
                false
            } else {
                usize::try_from(index)
                    .ok()
                    .is_some_and(|index| index < values.len())
            };
            Ok(return_one(present))
        }
        Value::Map(entries) => {
            ensure_supported_map_key(key)?;
            Ok(return_one(entries.get(key).is_some()))
        }
        _ => Err(VmError::TypeMismatch("bytes/array/map")),
    }
}

pub(super) fn builtin_get(args: &[Value]) -> VmResult<CallReturn> {
    let container = arg::<&Value>(args, 0, "get container")?;
    let key = arg::<&Value>(args, 1, "get key")?;
    match container {
        Value::Array(values) => {
            let index = key.as_int()?;
            if index < 0 {
                return Err(VmError::HostError(
                    "array index must be non-negative".to_string(),
                ));
            }
            let index = usize::try_from(index)
                .map_err(|_| VmError::HostError("array index overflow".to_string()))?;
            Ok(return_one(values.get(index).cloned().ok_or_else(|| {
                VmError::HostError(format!("array index {index} out of bounds"))
            })?))
        }
        Value::Map(entries) => {
            ensure_supported_map_key(key)?;
            Ok(return_one(entries.get(key).cloned().ok_or_else(|| {
                VmError::HostError("map key not found".to_string())
            })?))
        }
        Value::Bytes(values) => {
            let index = key.as_int()?;
            if index < 0 {
                return Err(VmError::HostError(
                    "bytes index must be non-negative".to_string(),
                ));
            }
            let index = usize::try_from(index)
                .map_err(|_| VmError::HostError("bytes index overflow".to_string()))?;
            Ok(return_one(i64::from(
                values.get(index).copied().ok_or_else(|| {
                    VmError::HostError(format!("bytes index {index} out of bounds"))
                })?,
            )))
        }
        Value::String(text) => {
            builtin_get_string_impl(text.as_str(), key.as_int()?).map(return_one)
        }
        _ => Err(VmError::TypeMismatch("bytes/array/map/string")),
    }
}

/// Return the runtime type name of a value.
#[pd_host_function(name = "type")]
pub(super) fn builtin_type_of_impl(value: VmValueRef<'_>) -> String {
    match value {
        Value::Null => "null",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Bool(_) => "bool",
        Value::String(_) => "string",
        Value::Bytes(_) => "bytes",
        Value::Array(_) => "array",
        Value::Map(_) => "map",
        Value::Callable(_) => "callable",
    }
    .to_string()
}

/// Compiler-private typed JSON decode. Not language-visible.
#[pd_host_function(name = "__json_decode_typed")]
pub(crate) fn builtin_json_decode_typed_impl(
    vm: &mut crate::vm::Vm,
    text: &str,
    descriptor: super::typed::VmBytesRef<'_>,
) -> VmResult<Value> {
    let raw = super::json::decode_json_text(text)?;
    super::logical_json::project_decoded(&raw, descriptor, json_names(vm))
}

/// Compiler-private typed JSON encode. Not language-visible.
#[pd_host_function(name = "__json_encode_typed")]
pub(crate) fn builtin_json_encode_typed_impl(
    vm: &mut crate::vm::Vm,
    value: VmValueRef<'_>,
    descriptor: super::typed::VmBytesRef<'_>,
) -> VmResult<String> {
    super::logical_json::encode_typed(value, descriptor, json_names(vm))
}

/// Compiler-private logical display. Not language-visible.
#[pd_host_function(name = "__logical_render")]
pub(crate) fn builtin_logical_render_impl(
    vm: &mut crate::vm::Vm,
    value: VmValueRef<'_>,
    descriptor: super::typed::VmBytesRef<'_>,
) -> VmResult<String> {
    super::logical_json::render_typed(value, descriptor, json_names(vm))
}

fn json_names(vm: &crate::vm::Vm) -> super::logical_json::JsonNames<'_> {
    super::logical_json::JsonNames {
        host: vm.host.named_struct_schemas.as_ref(),
        guest: &vm.program().named_struct_decls,
    }
}

/// Convert a value into a display string.
#[pd_host_function(name = "__to_string")]
pub(crate) fn builtin_to_string_impl(value: VmValueRef<'_>) -> String {
    render_value_for_display(value)
}

/// Decode a guest array of UTF-16 code units into a host string.
///
/// Each element must be an `Int` in `0..=0xFFFF`. Surrogate pairs and unpaired
/// surrogates are decoded with `String::from_utf16_lossy`, which substitutes
/// U+FFFD for a lone surrogate instead of failing or panicking.
fn decode_utf16_units(units: &[Value]) -> VmResult<String> {
    let units = units
        .iter()
        .map(|value| match value {
            Value::Int(unit) => {
                u16::try_from(*unit).map_err(|_| VmError::TypeMismatch("UTF-16 code unit"))
            }
            _ => Err(VmError::TypeMismatch("UTF-16 code unit")),
        })
        .collect::<VmResult<Vec<u16>>>()?;
    Ok(String::from_utf16_lossy(&units))
}

/// Compiler-private UTF-16 code-unit array to text conversion. Not
/// language-visible.
#[pd_host_function(name = "__compat_units_to_text")]
pub(super) fn builtin_compat_units_to_text_impl(units: VmArrayRef<'_>) -> VmResult<String> {
    decode_utf16_units(units)
}

/// Compiler-private text to UTF-16 code-unit array conversion. Not
/// language-visible.
///
/// Encodes with `str::encode_utf16`, so every element is an `Int` in
/// `0..=0xFFFF`: BMP scalars yield one unit and astral scalars yield a
/// surrogate pair (`0xD800..=0xDFFF`).
#[pd_host_function(name = "__compat_text_to_units")]
pub(super) fn builtin_compat_text_to_units_impl(text: &str) -> VmArray {
    text.encode_utf16()
        .map(|unit| Value::Int(i64::from(unit)))
        .collect()
}

/// Render a format template against an array of positional values.
#[pd_host_function(name = "__format_template")]
pub(super) fn builtin_format_template_impl(
    template: &str,
    values: VmArrayRef<'_>,
) -> VmResult<String> {
    ParsedFormat::parse(template, values, &NoNamedArguments)
        .map(|parsed| parsed.to_string())
        .map_err(|offset| {
            VmError::HostError(format!(
                "format string and arguments are incompatible at byte {offset}: {template}"
            ))
        })
}

fn render_value_for_display(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Int(v) => v.to_string(),
        Value::Float(v) => v.to_string(),
        Value::Bool(v) => v.to_string(),
        Value::String(v) => v.as_str().to_string(),
        Value::Bytes(v) => render_bytes_for_display(v.as_ref()),
        Value::Array(values) => {
            let parts = values
                .iter()
                .map(render_value_for_display)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{parts}]")
        }
        Value::Map(entries) => {
            let parts = entries
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        render_value_for_display(key),
                        render_value_for_display(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{parts}}}")
        }
        Value::Callable(callable) => match callable.kind {
            crate::CallableKind::FunctionItem => format!("<fn#{}>", callable.prototype_id),
            crate::CallableKind::Closure => format!("<closure#{}>", callable.prototype_id),
            crate::CallableKind::HostFunction => format!("<host-fn#{}>", callable.prototype_id),
        },
    }
}

fn render_bytes_for_display(bytes: &[u8]) -> String {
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

impl FormatArgument for Value {
    fn supports_format(&self, specifier: &Specifier) -> bool {
        match self {
            Value::Null => matches!(specifier.format, Format::Display | Format::Debug),
            Value::Int(_) => true,
            Value::Float(_) => matches!(
                specifier.format,
                Format::Display | Format::Debug | Format::LowerExp | Format::UpperExp
            ),
            Value::Bool(_) => matches!(specifier.format, Format::Display | Format::Debug),
            Value::String(_) | Value::Bytes(_) => {
                matches!(specifier.format, Format::Display | Format::Debug)
            }
            Value::Array(_) | Value::Map(_) | Value::Callable(_) => {
                matches!(specifier.format, Format::Display | Format::Debug)
            }
        }
    }

    fn fmt_display(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Int(value) => std::fmt::Display::fmt(value, f),
            Value::Float(value) => std::fmt::Display::fmt(value, f),
            Value::Bool(value) => std::fmt::Display::fmt(value, f),
            Value::String(value) => std::fmt::Display::fmt(value.as_str(), f),
            Value::Bytes(_) | Value::Array(_) | Value::Map(_) | Value::Callable(_) => {
                f.write_str(render_value_for_display(self).as_str())
            }
        }
    }

    fn fmt_debug(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Int(value) => std::fmt::Debug::fmt(value, f),
            Value::Float(value) => std::fmt::Debug::fmt(value, f),
            Value::Bool(value) => std::fmt::Debug::fmt(value, f),
            Value::String(value) => std::fmt::Debug::fmt(value.as_str(), f),
            Value::Bytes(_) => f.write_str(render_value_for_display(self).as_str()),
            Value::Array(values) => {
                let mut list = f.debug_list();
                for value in values.iter() {
                    list.entry(value);
                }
                list.finish()
            }
            Value::Map(entries) => {
                let mut map = f.debug_map();
                for (key, value) in entries.iter() {
                    map.entry(key, value);
                }
                map.finish()
            }
            Value::Callable(_) => f.write_str(render_value_for_display(self).as_str()),
        }
    }

    fn fmt_octal(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::Octal::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn fmt_lower_hex(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::LowerHex::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn fmt_upper_hex(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::UpperHex::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn fmt_binary(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::Binary::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn fmt_lower_exp(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::LowerExp::fmt(value, f),
            Value::Float(value) => std::fmt::LowerExp::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn fmt_upper_exp(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(value) => std::fmt::UpperExp::fmt(value, f),
            Value::Float(value) => std::fmt::UpperExp::fmt(value, f),
            _ => Err(std::fmt::Error),
        }
    }

    fn to_usize(&self) -> Result<usize, ()> {
        match self {
            Value::Int(value) => usize::try_from(*value).map_err(|_| ()),
            _ => Err(()),
        }
    }
}

/// Update an array entry and return the updated array.
#[pd_host_function(name = "set")]
pub(super) fn builtin_set_array_impl(
    mut items: VmArrayHandle,
    index: i64,
    value: VmValueOwned,
) -> VmResult<VmArrayHandle> {
    let items_mut = Arc::make_mut(&mut items);
    if index < 0 {
        return Err(VmError::HostError(
            "array index must be non-negative".to_string(),
        ));
    }
    let index = usize::try_from(index)
        .map_err(|_| VmError::HostError("array index overflow".to_string()))?;
    if index < items_mut.len() {
        items_mut[index] = value;
    } else if index == items_mut.len() {
        items_mut.push(value);
    } else {
        return Err(VmError::HostError(format!(
            "array index {index} out of bounds"
        )));
    }
    Ok(items)
}

pub(crate) fn builtin_set_array_shared_impl(
    mut items: SharedArray,
    index: i64,
    value: AnyValue,
) -> VmResult<SharedArray> {
    let items_mut = Arc::make_mut(&mut items);
    if index < 0 {
        return Err(VmError::HostError(
            "array index must be non-negative".to_string(),
        ));
    }
    let index = usize::try_from(index)
        .map_err(|_| VmError::HostError("array index overflow".to_string()))?;
    if index < items_mut.len() {
        items_mut[index] = value;
    } else if index == items_mut.len() {
        items_mut.push(value);
    } else {
        return Err(VmError::HostError(format!(
            "array index {index} out of bounds"
        )));
    }
    Ok(items)
}

/// Update a map entry and return the updated map.
#[pd_host_function(name = "set")]
pub(super) fn builtin_set_map_impl(
    mut entries: VmMapHandle,
    key: VmValueOwned,
    value: VmValueOwned,
) -> VmMapHandle {
    let entries_mut = Arc::make_mut(&mut entries);
    if matches!(value, Value::Null) {
        entries_mut.remove(&key);
    } else {
        entries_mut.insert(key, value);
    }
    entries
}

pub(crate) fn builtin_set_map_shared_impl(
    mut entries: SharedMap,
    key: AnyValue,
    value: AnyValue,
) -> SharedMap {
    let entries_mut = Arc::make_mut(&mut entries);
    if matches!(value, Value::Null) {
        entries_mut.remove(&key);
    } else {
        entries_mut.insert(key, value);
    }
    entries
}

pub(crate) fn ensure_supported_map_key(key: &Value) -> VmResult<()> {
    if matches!(key, Value::Callable(_)) {
        return Err(VmError::HostError(
            "callable values are not supported as map keys".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn builtin_set_owned(container: Value, key: Value, value: Value) -> VmResult<Value> {
    match container {
        Value::Array(values) => {
            builtin_set_array_shared_impl(values, key.as_int()?, value).map(Value::Array)
        }
        Value::Map(entries) => {
            ensure_supported_map_key(&key)?;
            Ok(Value::Map(builtin_set_map_shared_impl(entries, key, value)))
        }
        _ => Err(VmError::TypeMismatch("array/map")),
    }
}

pub(super) fn builtin_set(args: &mut [Value]) -> VmResult<CallReturn> {
    let container = take_arg(args, 0, "set container")?;
    let key = take_arg(args, 1, "set key")?;
    let value = take_arg(args, 2, "set value")?;
    builtin_set_owned(container, key, value).map(return_one)
}

/// Insert or remove one map entry and return the updated map.
///
/// `remove` is the only deletion signal. A null value is stored when
/// `remove` is false, so Unit data is not mistaken for a missing key.
pub(crate) fn builtin_map_edit_owned(
    mut entries: SharedMap,
    key: AnyValue,
    value: AnyValue,
    remove: bool,
) -> VmResult<SharedMap> {
    ensure_supported_map_key(&key)?;
    let entries_mut = Arc::make_mut(&mut entries);
    if remove {
        entries_mut.remove(&key);
    } else {
        entries_mut.insert(key, value);
    }
    Ok(entries)
}

/// Compiler-private map insert or removal. Not language-visible.
#[pd_host_function(name = "__map_edit")]
pub(crate) fn builtin_map_edit_impl(
    entries: VmMapHandle,
    key: VmValueOwned,
    value: VmValueOwned,
    remove: bool,
) -> VmResult<VmMapHandle> {
    builtin_map_edit_owned(entries, key, value, remove)
}

pub(super) fn execute_map_edit(args: &mut [Value]) -> VmResult<CallReturn> {
    let container = take_arg(args, 0, "map edit container")?;
    let key = take_arg(args, 1, "map edit key")?;
    let value = take_arg(args, 2, "map edit value")?;
    let remove = take_arg(args, 3, "map edit remove")?;
    let Value::Map(entries) = container else {
        return Err(VmError::TypeMismatch("map"));
    };
    let Value::Bool(remove) = remove else {
        return Err(VmError::TypeMismatch("bool"));
    };
    builtin_map_edit_owned(entries, key, value, remove)
        .map(|entries| return_one(Value::Map(entries)))
}

/// Return an array of container keys or indices.
#[pd_host_function(name = "keys")]
pub(super) fn builtin_keys_array_impl(items: VmArrayRef<'_>) -> VmArray {
    (0..items.len())
        .map(|index| Value::Int(index as i64))
        .collect::<Vec<_>>()
}

/// Return an array of map keys.
#[pd_host_function(name = "keys")]
pub(super) fn builtin_keys_map_impl(entries: VmMapRef<'_>) -> VmArray {
    entries
        .iter()
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>()
}

pub(super) fn builtin_keys(args: &[Value]) -> VmResult<CallReturn> {
    let container = arg::<&Value>(args, 0, "keys container")?;
    match container {
        Value::Array(values) => Ok(return_one(
            (0..values.len())
                .map(|index| Value::Int(index as i64))
                .collect::<Vec<_>>(),
        )),
        Value::Map(entries) => Ok(return_one(
            entries
                .iter()
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>(),
        )),
        _ => Err(VmError::TypeMismatch("array/map")),
    }
}

/// Return the number of entries in an array or map.
#[pd_host_function(name = "count")]
pub(super) fn builtin_count_array_impl(items: VmArrayRef<'_>) -> i64 {
    items.len() as i64
}

/// Return the number of entries in a map.
#[pd_host_function(name = "count")]
pub(super) fn builtin_count_map_impl(entries: VmMapRef<'_>) -> i64 {
    entries.len() as i64
}

pub(super) fn builtin_count(args: &[Value]) -> VmResult<CallReturn> {
    let container = arg::<&Value>(args, 0, "count container")?;
    match container {
        Value::Array(values) => Ok(return_one(values.len())),
        Value::Map(entries) => Ok(return_one(entries.len())),
        _ => Err(VmError::TypeMismatch("array/map")),
    }
}

/// Abort execution if the condition is false.
#[pd_host_function(name = "assert")]
pub(super) fn builtin_assert_impl(condition: bool) -> VmResult<()> {
    if condition {
        Ok(())
    } else {
        Err(VmError::HostError("assertion failed".to_string()))
    }
}

/// Return true when `needle` is found within `text`.
#[pd_host_function(name = "string_contains")]
pub(crate) fn builtin_string_contains_impl(text: VmStringRef<'_>, needle: VmStringRef<'_>) -> bool {
    text.contains(needle)
}

/// Replace non-overlapping literal `needle` matches in `text`.
#[pd_host_function(name = "string_replace_literal")]
pub(crate) fn builtin_string_replace_literal_impl(
    text: VmStringRef<'_>,
    needle: VmStringRef<'_>,
    replacement: VmStringRef<'_>,
) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    text.replace(needle, replacement)
}

/// Lower ASCII `A`-`Z` bytes in `text` while preserving UTF-8.
#[pd_host_function(name = "string_lower_ascii")]
pub(crate) fn builtin_string_lower_ascii_impl(text: VmStringRef<'_>) -> String {
    let mut out = text.as_bytes().to_vec();
    for byte in &mut out {
        if byte.is_ascii_uppercase() {
            *byte = byte.to_ascii_lowercase();
        }
    }
    String::from_utf8(out).expect("ASCII-only byte changes preserve UTF-8")
}

/// Split `text` on non-overlapping literal `delimiter` matches.
#[pd_host_function(name = "string_split_literal")]
pub(crate) fn builtin_string_split_literal_impl(
    text: VmStringRef<'_>,
    delimiter: VmStringRef<'_>,
) -> VmArray {
    if delimiter.is_empty() {
        return vec![Value::string(text.to_string())];
    }
    text.split(delimiter)
        .map(|part| Value::string(part.to_string()))
        .collect()
}

/// Initialize the hidden iterator used by borrowed map for-in loops.
#[allow(dead_code)]
#[pd_host_function(name = "__map_iter_init")]
fn builtin_map_iter_init_metadata(map: VmMapRef<'_>, _slot: i64) -> VmMapHandle {
    Arc::new(map.clone())
}

/// Advance a hidden borrowed-map iterator.
#[allow(dead_code)]
#[pd_host_function(name = "__map_iter_next")]
fn builtin_map_iter_next_metadata(_slot: i64) -> bool {
    false
}

/// Move the current iterator key into the loop binding.
#[allow(dead_code)]
#[pd_host_function(name = "__map_iter_take_key")]
fn builtin_map_iter_take_key_metadata(_slot: i64) -> Value {
    Value::Null
}

/// Move the current iterator value into the loop binding.
#[allow(dead_code)]
#[pd_host_function(name = "__map_iter_take_value")]
fn builtin_map_iter_take_value_metadata(_slot: i64) -> Value {
    Value::Null
}

/// Release a hidden borrowed-map iterator after loop exit.
#[allow(dead_code)]
#[pd_host_function(name = "__map_iter_close")]
fn builtin_map_iter_close_metadata(map: VmMapRef<'_>, _slot: i64) -> VmMapHandle {
    Arc::new(map.clone())
}

// ---- standard host module ownership ---------------------------------------

/// The standard `core` host module: one descriptor owner per host
/// function.
pub(super) fn core_host_module() -> super::host_modules::StandardHostModule {
    const OWNED: &[fn() -> crate::host_extension::HostFunctionDescriptor] = &[
        builtin_bind_callable_metadata_descriptor,
        builtin_detach_local_metadata_descriptor,
        builtin_checked_int_from_number_metadata_descriptor,
        builtin_len_string_descriptor,
        builtin_len_array_descriptor,
        builtin_len_bytes_descriptor,
        builtin_len_map_descriptor,
        builtin_slice_string_descriptor,
        builtin_slice_array_descriptor,
        builtin_slice_bytes_descriptor,
        builtin_concat_string_descriptor,
        builtin_concat_array_descriptor,
        builtin_concat_bytes_descriptor,
        builtin_array_new_descriptor,
        builtin_array_push_typed_descriptor,
        builtin_map_new_descriptor,
        builtin_get_string_descriptor,
        builtin_get_array_descriptor,
        builtin_get_bytes_descriptor,
        builtin_get_map_descriptor,
        builtin_has_array_descriptor,
        builtin_has_bytes_descriptor,
        builtin_has_map_descriptor,
        builtin_type_of_descriptor,
        builtin_to_string_descriptor,
        builtin_compat_units_to_text_descriptor,
        builtin_compat_text_to_units_descriptor,
        builtin_format_template_descriptor,
        builtin_set_array_descriptor,
        builtin_set_map_descriptor,
        builtin_map_edit_descriptor,
        builtin_json_decode_typed_descriptor,
        builtin_json_encode_typed_descriptor,
        builtin_logical_render_descriptor,
        builtin_keys_array_descriptor,
        builtin_keys_map_descriptor,
        builtin_count_array_descriptor,
        builtin_count_map_descriptor,
        builtin_assert_descriptor,
        builtin_string_contains_descriptor,
        builtin_string_replace_literal_descriptor,
        builtin_string_lower_ascii_descriptor,
        builtin_string_split_literal_descriptor,
        builtin_map_iter_init_metadata_descriptor,
        builtin_map_iter_next_metadata_descriptor,
        builtin_map_iter_take_key_metadata_descriptor,
        builtin_map_iter_take_value_metadata_descriptor,
        builtin_map_iter_close_metadata_descriptor,
    ];
    super::host_modules::descriptor_only_module("core", OWNED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::BuiltinFunction;
    use crate::vm::Vm;
    use crate::{BytecodeBuilder, OpCode, Program};
    use std::sync::Arc;

    #[test]
    fn internal_builtins_have_unique_reserved_call_indices() {
        let reserved = [
            (BuiltinFunction::CheckedIntFromNumber, 0xFF90),
            (BuiltinFunction::CompatUnitsToText, 0xFF91),
            (BuiltinFunction::CompatTextToUnits, 0xFF92),
            (BuiltinFunction::MapIterInit, 0xFF99),
            (BuiltinFunction::MapIterNext, 0xFF98),
            (BuiltinFunction::MapIterTakeKey, 0xFF97),
            (BuiltinFunction::MapIterTakeValue, 0xFF96),
            (BuiltinFunction::MapIterClose, 0xFF95),
            (BuiltinFunction::BindCallable, 0xFF94),
            (BuiltinFunction::DetachLocal, 0xFF93),
            (BuiltinFunction::MapEdit, 0xFF8F),
        ];
        for (builtin, index) in reserved {
            assert_eq!(builtin.call_index(), index);
            assert_eq!(BuiltinFunction::from_call_index(index), Some(builtin));
        }
        for name in [
            "__bind_callable",
            "__detach_local",
            "__checked_int_from_number",
            "__compat_units_to_text",
            "__compat_text_to_units",
        ] {
            assert!(
                !crate::builtins::language_builtin_specs()
                    .iter()
                    .any(|spec| spec.name == name),
                "internal callable metadata operation must not be language-visible: {name}"
            );
        }
    }

    #[test]
    fn callable_map_keys_are_rejected() {
        let callable = Value::Callable(Arc::new(crate::CallableValue {
            prototype_id: 0,
            kind: crate::CallableKind::FunctionItem,
            env: None,
        }));
        let err = builtin_set_owned(Value::map(Vec::new()), callable, Value::Int(1))
            .expect_err("callable map key should fail");
        assert!(err.to_string().contains("not supported as map keys"));
    }

    #[test]
    fn array_push_detaches_shared_array_before_write() {
        let shared = Value::array(vec![Value::Int(1)]);
        let alias = shared.clone();

        let mut args = [shared, Value::Int(2)];
        let out = builtin_array_push(&mut args).expect("array push should work");
        let [Value::Array(result)] = out.as_slice() else {
            panic!("expected array result");
        };
        let Value::Array(alias_values) = &alias else {
            panic!("expected array alias");
        };

        assert_eq!(alias_values.as_ref(), &vec![Value::Int(1)]);
        assert_eq!(result.as_ref(), &vec![Value::Int(1), Value::Int(2)]);
        assert!(
            !Arc::ptr_eq(alias_values, result),
            "mutating a shared array should detach backing storage"
        );
    }

    #[test]
    fn set_detaches_shared_array_before_write() {
        let shared = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let alias = shared.clone();

        let mut args = [shared, Value::Int(0), Value::Int(9)];
        let out = builtin_set(&mut args).expect("array set should work");
        let [Value::Array(result)] = out.as_slice() else {
            panic!("expected array result");
        };
        let Value::Array(alias_values) = &alias else {
            panic!("expected array alias");
        };

        assert_eq!(alias_values.as_ref(), &vec![Value::Int(1), Value::Int(2)]);
        assert_eq!(result.as_ref(), &vec![Value::Int(9), Value::Int(2)]);
        assert!(
            !Arc::ptr_eq(alias_values, result),
            "mutating a shared array should detach backing storage"
        );
    }

    #[test]
    fn set_detaches_shared_map_before_write() {
        let shared = Value::map(vec![(Value::string("k"), Value::Int(1))]);
        let alias = shared.clone();

        let mut args = [shared, Value::string("k"), Value::Int(9)];
        let out = builtin_set(&mut args).expect("map set should work");
        let [Value::Map(result)] = out.as_slice() else {
            panic!("expected map result");
        };
        let Value::Map(alias_entries) = &alias else {
            panic!("expected map alias");
        };

        assert_eq!(alias_entries.len(), 1);
        assert_eq!(alias_entries.get(&Value::string("k")), Some(&Value::Int(1)));
        assert_eq!(result.len(), 1);
        assert_eq!(result.get(&Value::string("k")), Some(&Value::Int(9)));
        assert!(
            !Arc::ptr_eq(alias_entries, result),
            "mutating a shared map should detach backing storage"
        );
    }

    #[test]
    fn set_map_null_removes_entry() {
        let shared = Value::map(vec![(Value::string("drop"), Value::Int(1))]);
        let alias = shared.clone();

        let mut args = [shared, Value::string("drop"), Value::Null];
        let out = builtin_set(&mut args).expect("map null set should work");
        let [Value::Map(result)] = out.as_slice() else {
            panic!("expected map result");
        };
        let Value::Map(alias_entries) = &alias else {
            panic!("expected map alias");
        };

        assert_eq!(alias_entries.len(), 1);
        assert_eq!(
            alias_entries.get(&Value::string("drop")),
            Some(&Value::Int(1))
        );
        assert_eq!(result.len(), 0);
        assert_eq!(result.get(&Value::string("drop")), None);
        assert!(
            !Arc::ptr_eq(alias_entries, result),
            "mutating a shared map should detach backing storage"
        );
    }

    #[test]
    fn has_map_uses_identity_for_heap_keys() {
        let key = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let alias = key.clone();
        let structural_peer = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let map = VmMap::from(vec![(key, Value::Bool(true))]);

        assert!(builtin_has_map_impl(&map, &alias));
        assert!(!builtin_has_map_impl(&map, &structural_peer));
    }

    #[test]
    fn has_dispatch_uses_identity_for_heap_keys() {
        let key = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let alias = key.clone();
        let structural_peer = Value::array(vec![Value::Int(1), Value::Int(2)]);
        let map = Value::map(vec![(key, Value::Bool(true))]);

        let alias_result = builtin_has(&[map.clone(), alias]).expect("builtin has should succeed");
        let [Value::Bool(alias_present)] = alias_result.as_slice() else {
            panic!("expected bool result");
        };
        assert!(*alias_present, "shared heap key should match by identity");

        let peer_result = builtin_has(&[map, structural_peer]).expect("builtin has should succeed");
        let [Value::Bool(peer_present)] = peer_result.as_slice() else {
            panic!("expected bool result");
        };
        assert!(
            !peer_present,
            "structural peer should not match a map key stored by heap identity"
        );
    }

    #[test]
    fn len_and_count_dispatch_return_shared_container_sizes() {
        let array = Value::array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]);
        let map = Value::map(vec![
            (Value::string("a"), Value::Int(1)),
            (Value::string("b"), Value::Int(2)),
        ]);

        let array_len =
            builtin_len(std::slice::from_ref(&array)).expect("array len should succeed");
        let [Value::Int(array_len)] = array_len.as_slice() else {
            panic!("expected int result");
        };
        assert_eq!(*array_len, 3);

        let array_count = builtin_count(&[array]).expect("array count should succeed");
        let [Value::Int(array_count)] = array_count.as_slice() else {
            panic!("expected int result");
        };
        assert_eq!(*array_count, 3);

        let map_len = builtin_len(std::slice::from_ref(&map)).expect("map len should succeed");
        let [Value::Int(map_len)] = map_len.as_slice() else {
            panic!("expected int result");
        };
        assert_eq!(*map_len, 2);

        let map_count = builtin_count(&[map]).expect("map count should succeed");
        let [Value::Int(map_count)] = map_count.as_slice() else {
            panic!("expected int result");
        };
        assert_eq!(*map_count, 2);
    }

    fn assert_assertion_failure(error: &VmError) {
        assert!(
            matches!(error, VmError::HostError(message) if message == "assertion failed"),
            "{error:?}"
        );
    }

    #[test]
    fn checked_int_from_number_preserves_all_tagged_int_inputs() {
        for expected in [
            i64::MIN,
            i64::MAX,
            9_007_199_254_740_993, // 2^53 + 1, not exactly representable as f64
            0,
            65_536,
        ] {
            assert_eq!(
                checked_number_to_int(NumberValue::Int(expected)).expect("tagged Int must pass"),
                expected,
                "tagged Int {expected} must be preserved without an f64 round trip"
            );
        }
    }

    #[test]
    fn checked_int_from_number_accepts_exact_finite_floats() {
        let lower = i64::MIN as f64;
        let upper = i64::MAX as f64;
        let largest_below_upper = f64::from_bits(upper.to_bits() - 1);
        for (input, expected) in [(0.0, 0), (-0.0, 0), (-1.0, -1), (lower, i64::MIN)] {
            assert_eq!(
                checked_number_to_int(NumberValue::Float(input))
                    .expect("exact finite float must pass"),
                expected,
                "float {input} must convert exactly"
            );
        }
        assert_eq!(
            checked_number_to_int(NumberValue::Float(largest_below_upper))
                .expect("largest f64 below 2^63 must pass"),
            largest_below_upper as i64
        );
    }

    #[test]
    fn checked_int_from_number_rejects_non_finite_and_out_of_range_floats() {
        let upper = i64::MAX as f64; // rounds up to 2^63, one past i64::MAX
        let lower = i64::MIN as f64; // -2^63, exactly representable
        let below_lower = f64::from_bits(lower.to_bits() + 1);
        for input in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            upper,
            below_lower,
        ] {
            let Err(error) = checked_number_to_int(NumberValue::Float(input)) else {
                panic!("float {input} must not convert");
            };
            assert_assertion_failure(&error);
        }
    }

    #[test]
    fn checked_int_from_number_rejects_inexact_floats_like_a_failed_assert() {
        for input in [0.5, -0.5, 65_535.5, f64::from_bits(1)] {
            let Err(error) = checked_number_to_int(NumberValue::Float(input)) else {
                panic!("inexact float {input} must not convert");
            };
            assert_assertion_failure(&error);
        }

        let mut vm = Vm::new(Program::new(Vec::new(), vec![OpCode::Ret as u8]));
        let Err(conversion) = crate::builtins::runtime::execute_builtin_call(
            &mut vm,
            BuiltinFunction::CheckedIntFromNumber,
            &mut [Value::Float(f64::NAN)],
        ) else {
            panic!("non-finite float must fail through the builtin dispatch");
        };
        let Err(assertion) = crate::builtins::runtime::execute_builtin_call(
            &mut vm,
            BuiltinFunction::Assert,
            &mut [Value::Bool(false)],
        ) else {
            panic!("a false assert must fail");
        };
        assert_eq!(
            format!("{conversion:?}"),
            format!("{assertion:?}"),
            "the conversion failure must reuse the builtin assert error payload"
        );
    }

    #[test]
    fn checked_int_from_number_rejects_non_number_values() {
        for value in [Value::Bool(true), Value::Null, Value::string("1")] {
            let Err(error) = builtin_checked_int_from_number(&[value]) else {
                panic!("non-number input must not convert");
            };
            assert!(
                matches!(error, VmError::TypeMismatch("number")),
                "non-number input must keep the number type mismatch: {error:?}"
            );
        }
    }

    #[test]
    fn checked_int_from_number_id_name_signature_and_arity_are_explicit() {
        let builtin = BuiltinFunction::from_call_index(0xFF90)
            .expect("checked number-to-int builtin must exist at call index 0xFF90");
        assert_eq!(builtin, BuiltinFunction::CheckedIntFromNumber);
        assert_eq!(builtin.call_index(), 0xFF90);
        assert_eq!(builtin.name(), "__checked_int_from_number");
        assert_eq!(builtin.arity(), 1);

        let signatures = builtin.callable_signatures();
        assert_eq!(signatures.len(), 1, "one callable schema is published");
        let signature = signatures[0];
        assert_eq!(signature.params.len(), 1);
        assert_eq!(
            signature.params[0].ty,
            crate::builtins::CallableParamType::Number
        );
        assert_eq!(signature.return_type, "int");

        for (argc, constants) in [(0u8, Vec::new()), (2u8, vec![Value::Int(1), Value::Int(1)])] {
            let mut code = BytecodeBuilder::new();
            for index in 0..argc {
                code.ldc(u32::from(index));
            }
            code.call(0xFF90, argc);
            code.ret();
            let mut vm = Vm::new(Program::new(constants, code.finish()));
            vm.set_jit_config(crate::JitConfig {
                enabled: false,
                hot_loop_threshold: 1,
                max_trace_len: 512,
            });
            vm.set_fuel(10_000_000);
            let Err(error) = vm.run() else {
                panic!("arity {argc} must be rejected");
            };
            match error {
                VmError::InvalidCallArity {
                    import,
                    expected,
                    got,
                } => {
                    assert_eq!(import, "__checked_int_from_number");
                    assert_eq!((expected, got), (1, argc));
                }
                other => panic!("unexpected arity error: {other:?}"),
            }
            assert_eq!(
                vm.aot_exec_count(),
                0,
                "the arity rejection must not enter the AOT backend"
            );
            assert_eq!(
                vm.jit_native_exec_count(),
                0,
                "the arity rejection must not enter native JIT"
            );
            vm.reset_for_reuse()
                .expect("the rejected arity VM must reset for reuse");
            assert_eq!(vm.host_context().resource_count(), 0);
        }
    }

    #[test]
    fn compat_units_to_text_decodes_bmp_text() {
        let units = [Value::Int(0x48), Value::Int(0x69), Value::Int(0x263A)];
        assert_eq!(
            builtin_compat_units_to_text_impl(&units).expect("decode BMP units"),
            "Hi\u{263A}"
        );
    }

    #[test]
    fn compat_units_to_text_decodes_astral_surrogate_pair() {
        let units = [Value::Int(0xD83D), Value::Int(0xDE00)];
        assert_eq!(
            builtin_compat_units_to_text_impl(&units).expect("decode surrogate pair"),
            "\u{1F600}"
        );
    }

    #[test]
    fn compat_units_to_text_decodes_empty_array() {
        let units: Vec<Value> = Vec::new();
        assert_eq!(
            builtin_compat_units_to_text_impl(&units).expect("decode empty units"),
            ""
        );
    }

    #[test]
    fn compat_units_to_text_replaces_lone_surrogate() {
        let units = [Value::Int(0xD83D)];
        assert_eq!(
            builtin_compat_units_to_text_impl(&units).expect("decode lone surrogate"),
            "\u{FFFD}"
        );
    }

    #[test]
    fn compat_units_to_text_rejects_out_of_range_int() {
        for invalid in [-1, 0x1_0000, i64::MAX] {
            let units = [Value::Int(invalid)];
            assert!(
                matches!(
                    builtin_compat_units_to_text_impl(&units),
                    Err(VmError::TypeMismatch("UTF-16 code unit"))
                ),
                "unit 0x{invalid:X} must be rejected"
            );
        }
    }

    #[test]
    fn compat_units_to_text_rejects_non_int() {
        for invalid in [
            Value::Null,
            Value::Bool(true),
            Value::Float(65.0),
            Value::string("A"),
        ] {
            let units = [invalid];
            assert!(
                matches!(
                    builtin_compat_units_to_text_impl(&units),
                    Err(VmError::TypeMismatch("UTF-16 code unit"))
                ),
                "non-int UTF-16 unit must be rejected"
            );
        }
    }

    #[test]
    fn compat_units_to_text_dispatches_through_builtin_call() {
        use crate::builtins::runtime::{BuiltinCallOutcome, execute_builtin_call};
        use crate::vm::Vm;
        use crate::{OpCode, Program};

        let mut vm = Vm::new(Program::new(Vec::new(), vec![OpCode::Ret as u8]));
        let mut args = [Value::array(vec![Value::Int(0x48), Value::Int(0x69)])];
        let outcome = execute_builtin_call(&mut vm, BuiltinFunction::CompatUnitsToText, &mut args)
            .expect("decode through builtin dispatch");

        let BuiltinCallOutcome::Return(values) = outcome else {
            panic!("compat units-to-text must return a value");
        };
        let [Value::String(text)] = values.as_slice() else {
            panic!("compat units-to-text must return one string");
        };
        assert_eq!(text.as_str(), "Hi");
    }

    #[test]
    fn compat_text_to_units_encodes_bmp_text() {
        assert_eq!(
            builtin_compat_text_to_units_impl("Hi\u{263A}"),
            vec![Value::Int(0x48), Value::Int(0x69), Value::Int(0x263A)]
        );
    }

    #[test]
    fn compat_text_to_units_encodes_astral_surrogate_pair() {
        assert_eq!(
            builtin_compat_text_to_units_impl("\u{1F600}"),
            vec![Value::Int(0xD83D), Value::Int(0xDE00)]
        );
    }

    #[test]
    fn compat_text_to_units_encodes_empty_string() {
        assert!(builtin_compat_text_to_units_impl("").is_empty());
    }

    #[test]
    fn compat_text_to_units_rejects_non_string() {
        for invalid in [
            Value::Null,
            Value::Bool(true),
            Value::Int(0x48),
            Value::array(vec![Value::Int(0x48)]),
            Value::bytes(vec![0x48]),
            Value::map(Vec::new()),
        ] {
            let args = [invalid];
            assert!(
                matches!(
                    builtin_compat_text_to_units(&args),
                    Err(VmError::TypeMismatch("string"))
                ),
                "non-string argument must be rejected"
            );
        }
    }

    #[test]
    fn compat_text_to_units_dispatches_through_builtin_call() {
        use crate::builtins::runtime::{BuiltinCallOutcome, execute_builtin_call};
        use crate::vm::Vm;
        use crate::{OpCode, Program};

        let mut vm = Vm::new(Program::new(Vec::new(), vec![OpCode::Ret as u8]));
        let mut args = [Value::string("\u{1F600}")];
        let outcome = execute_builtin_call(&mut vm, BuiltinFunction::CompatTextToUnits, &mut args)
            .expect("encode through builtin dispatch");

        let BuiltinCallOutcome::Return(values) = outcome else {
            panic!("compat text-to-units must return a value");
        };
        let [Value::Array(units)] = values.as_slice() else {
            panic!("compat text-to-units must return one array");
        };
        assert_eq!(
            units.as_ref(),
            &vec![Value::Int(0xD83D), Value::Int(0xDE00)]
        );
    }
}
