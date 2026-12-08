//! The JavaScript expressions that read a variable's value in a paused Wasm
//! frame, for the bindings of [Scopes], from its DWARF location and type.
//!
//! A debugger evaluates them with V8's Wasm debug proxy: `locals[N].value`
//! is local `N` of the frame and `globals[N].value` is global `N` (a Number
//! for i32, f32 and f64, and a BigInt for i64), and `memories[0]` is the
//! memory that DWARF addresses point into. Indices are the emitted module's.
//! Expressions that read memory get a `DataView` of it as `V`. Base types
//! and C-like enums are read, and pointers and references are shown as
//! their addresses.
//!
//! A location or type that isn't read exactly has no expression, so the
//! variable is unavailable: a missing value is better than a wrong one. An
//! expression may also throw, for example on a read outside the memory,
//! which a debugger shows as unavailable too.
//!
//! [Scopes]: https://tc39.es/ecma426/branch/proposal-scopes/

use super::dwarf::R;
use crate::ValType;
use gimli::{constants, read, AttributeValue, Reader};

/// Where a variable is in the emitted module, as JavaScript expressions.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Place {
    /// The value of a local or global, of a Wasm type.
    Value(String, ValType),
    /// An address computed from them, as an unsigned Number.
    Address(String),
    /// Memory at an address.
    Memory(String),
}

/// A variable's type, as far as bindings read it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Type {
    /// A `DW_TAG_base_type`, with its encoding and size in bytes.
    Base(constants::DwAte, u64),
    /// `()`, or another type without a size.
    Unit,
    /// A pointer or reference: its address.
    Address,
    /// A C-like enumeration of an integer type: each value with its name.
    Enum(constants::DwAte, u64, Vec<(i64, String)>),
}

/// The emitted index and type of the input locals and globals that the
/// expressions of one function's code use.
pub(crate) struct Indices<'a> {
    pub local: &'a dyn Fn(u32) -> Option<(u32, ValType)>,
    pub global: &'a dyn Fn(u32) -> Option<(u32, ValType)>,
    /// Whether the function makes no calls and writes no globals, so that
    /// it is always the innermost frame and the globals, such as the stack
    /// pointer, have its values.
    pub leaf: bool,
}

/// The address that a `DW_AT_frame_base` expression gives, which LLVM puts
/// in a local, or in the stack pointer global for functions that don't move
/// it.
pub(crate) fn frame_base(
    expression: &read::Expression<R>,
    encoding: gimli::Encoding,
    indices: &Indices,
) -> Option<String> {
    match &operations(expression, encoding)?[..] {
        [read::Operation::WasmLocal { index }, read::Operation::StackValue] => {
            match (indices.local)(*index)? {
                (index, ValType::I32) => Some(format!("locals[{index}].value>>>0")),
                _ => None,
            }
        }
        // In an outer frame, the global is an inner frame's stack pointer.
        [read::Operation::WasmGlobal { index }, read::Operation::StackValue] if indices.leaf => {
            match (indices.global)(*index)? {
                (index, ValType::I32) => Some(format!("globals[{index}].value>>>0")),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Where a DWARF location expression puts a variable, given the frame
/// base's address. As in LLVM's output for Wasm, `DW_OP_WASM_location`
/// pushes the value of a local or global, and the result is the variable's
/// value with `DW_OP_stack_value` at the end, or else its address. Only
/// `DW_OP_fbreg`, `DW_OP_plus_uconst` and `DW_OP_deref` are read besides.
pub(crate) fn place(
    expression: &read::Expression<R>,
    encoding: gimli::Encoding,
    frame_base: Option<&str>,
    indices: &Indices,
) -> Option<Place> {
    let ops = operations(expression, encoding)?;
    let (last, ops) = match ops.split_last()? {
        (read::Operation::StackValue, ops) => (true, ops),
        _ => (false, &ops[..]),
    };
    let mut place = None;
    for op in ops {
        place = Some(match (op, place) {
            (read::Operation::WasmLocal { index }, None) => {
                let (index, ty) = (indices.local)(*index)?;
                Place::Value(format!("locals[{index}].value"), ty)
            }
            // In an outer frame, a callee may have changed the global.
            (read::Operation::WasmGlobal { index }, None) if indices.leaf => {
                let (index, ty) = (indices.global)(*index)?;
                Place::Value(format!("globals[{index}].value"), ty)
            }
            (read::Operation::FrameOffset { offset }, None) => {
                Place::Address(plus(frame_base?, *offset))
            }
            (read::Operation::PlusConstant { value }, Some(p)) => {
                Place::Address(plus(&address(p)?, i64::try_from(*value).ok()?))
            }
            (
                read::Operation::Deref {
                    base_type,
                    size: 4,
                    space: false,
                },
                Some(p),
            ) if base_type.0 == 0 => Place::Address(format!("V.getUint32({},true)", address(p)?)),
            _ => return None,
        });
    }
    match (place?, last) {
        (place, true) => Some(place),
        (place, false) => Some(Place::Memory(address(place)?)),
    }
}

fn operations(
    expression: &read::Expression<R>,
    encoding: gimli::Encoding,
) -> Option<Vec<read::Operation<R>>> {
    let mut ops = Vec::new();
    let mut rest = expression.0.clone();
    while !rest.is_empty() {
        ops.push(read::Operation::parse(&mut rest, encoding).ok()?);
        if ops.len() > 8 {
            return None;
        }
    }
    Some(ops)
}

/// A place's value as an unsigned address.
fn address(place: Place) -> Option<String> {
    match place {
        Place::Value(v, ValType::I32) => Some(format!("{v}>>>0")),
        Place::Address(a) => Some(a),
        _ => None,
    }
}

fn plus(address: &str, offset: i64) -> String {
    match offset {
        0 => address.to_owned(),
        o if o < 0 => format!("({address})-{}", o.unsigned_abs()),
        o => format!("({address})+{o}"),
    }
}

/// The expression that reads a value of type `ty` at `place`.
pub(crate) fn expression(place: &Place, ty: &Type) -> Option<String> {
    let e = match place {
        Place::Memory(a) => format!("(A=>{})({a})", render(ty, "A")?),
        Place::Value(v, wasm) => value(v, *wasm, ty)?,
        // A computed address is only the value of a pointer.
        Place::Address(a) => match ty {
            Type::Address => a.clone(),
            _ => return None,
        },
    };
    // Bind `V` once for every read of memory.
    Some(match e.contains("V.") {
        true => format!("(V=>{e})(new DataView(memories[0].buffer))"),
        false => e,
    })
}

/// A value of type `ty` held in a Wasm value `v` of type `wasm`. Integers
/// narrower than 32 bits have undefined upper bits in an i32.
fn value(v: &str, wasm: ValType, ty: &Type) -> Option<String> {
    use constants::*;
    let (encoding, size) = match ty {
        Type::Base(encoding, size) => (*encoding, *size),
        Type::Enum(encoding, size, values) => {
            return Some(names(
                values,
                &value(v, wasm, &Type::Base(*encoding, *size))?,
            ))
        }
        Type::Address if wasm == ValType::I32 => return Some(format!("{v}>>>0")),
        Type::Unit => return Some("({})".to_owned()),
        _ => return None,
    };
    let (signed, unsigned) = signedness(encoding);
    Some(match (wasm, size) {
        (ValType::I32, 4) if signed => v.to_owned(),
        (ValType::I32, 4) if unsigned => format!("{v}>>>0"),
        (ValType::I32, 4) if encoding == DW_ATE_UTF => format!("String.fromCodePoint({v}>>>0)"),
        (ValType::I32, 2) if signed => format!("{v}<<16>>16"),
        (ValType::I32, 2) if unsigned => format!("{v}&65535"),
        (ValType::I32, 1) if signed => format!("{v}<<24>>24"),
        (ValType::I32, 1) if unsigned => format!("{v}&255"),
        (ValType::I32, 1) if encoding == DW_ATE_boolean => format!("({v}&1)!==0"),
        (ValType::I64, 8) if signed => v.to_owned(),
        (ValType::I64, 8) if unsigned => format!("BigInt.asUintN(64,{v})"),
        (ValType::F32, 4) | (ValType::F64, 8) if encoding == DW_ATE_float => v.to_owned(),
        _ => return None,
    })
}

/// A value of type `ty` in memory at address `a`, read through `V`.
fn render(ty: &Type, a: &str) -> Option<String> {
    Some(match ty {
        Type::Base(encoding, size) => scalar(*encoding, *size, a)?,
        Type::Unit => "({})".to_owned(),
        Type::Address => format!("V.getUint32({a},true)"),
        Type::Enum(encoding, size, values) => names(values, &scalar(*encoding, *size, a)?),
    })
}

/// The name of each value of `v`, or `v` for others, which are invalid.
fn names(values: &[(i64, String)], v: &str) -> String {
    let names: Vec<String> = values
        .iter()
        .map(|(value, name)| format!("\"{value}\":{}", json_string(name)))
        .collect();
    format!("(v=>({{{}}})[v]??v)({v})", names.join(","))
}

/// A base type's value in memory at `a`, which is little-endian.
fn scalar(encoding: constants::DwAte, size: u64, a: &str) -> Option<String> {
    use constants::*;
    let (signed, unsigned) = signedness(encoding);
    if size == 16 && (signed || unsigned) {
        let high = if signed {
            "getBigInt64"
        } else {
            "getBigUint64"
        };
        return Some(format!(
            "(V.getBigUint64({a},true)|V.{high}({a}+8,true)<<64n)"
        ));
    }
    let get = match size {
        1 if signed => "getInt8",
        1 if unsigned || encoding == DW_ATE_boolean => "getUint8",
        2 if signed => "getInt16",
        2 if unsigned => "getUint16",
        4 if signed => "getInt32",
        4 if unsigned || encoding == DW_ATE_UTF => "getUint32",
        8 if signed => "getBigInt64",
        8 if unsigned => "getBigUint64",
        4 if encoding == DW_ATE_float => "getFloat32",
        8 if encoding == DW_ATE_float => "getFloat64",
        _ => return None,
    };
    let little_endian = if size > 1 { ",true" } else { "" };
    let read = format!("V.{get}({a}{little_endian})");
    Some(if encoding == DW_ATE_boolean {
        format!("{read}!==0")
    } else if encoding == DW_ATE_UTF {
        format!("String.fromCodePoint({read})")
    } else {
        read
    })
}

/// Whether an encoding is of signed integers, and whether of unsigned ones.
fn signedness(encoding: constants::DwAte) -> (bool, bool) {
    use constants::*;
    (
        encoding == DW_ATE_signed || encoding == DW_ATE_signed_char,
        encoding == DW_ATE_unsigned || encoding == DW_ATE_unsigned_char,
    )
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The type of a `DW_AT_type`, as far as bindings read it. One whose
/// DWARF can't be read is unavailable.
pub(crate) fn ty(unit: read::UnitRef<R>, offset: gimli::UnitOffset) -> Option<Type> {
    Types { unit }.ty(offset).ok().flatten()
}

struct Types<'a> {
    unit: read::UnitRef<'a, R>,
}

impl Types<'_> {
    /// The type at `offset`.
    fn ty(&self, offset: gimli::UnitOffset) -> gimli::Result<Option<Type>> {
        let Some((offset, entry)) = self.definition(offset)? else {
            return Ok(None);
        };
        let size = byte_size(&entry);
        let next = self.reference(&entry, constants::DW_AT_type);
        Ok(match entry.tag() {
            constants::DW_TAG_base_type => base(&entry),
            constants::DW_TAG_pointer_type
            | constants::DW_TAG_reference_type
            | constants::DW_TAG_rvalue_reference_type => {
                let size = size.unwrap_or(u64::from(self.unit.encoding().address_size));
                (size == 4).then_some(Type::Address)
            }
            constants::DW_TAG_enumeration_type => self.enumeration(offset, next, size)?,
            _ => None,
        })
    }

    /// The entry that defines the type at `offset`, through typedefs and
    /// qualifiers, and its offset.
    fn definition(
        &self,
        mut offset: gimli::UnitOffset,
    ) -> gimli::Result<Option<(gimli::UnitOffset, read::DebuggingInformationEntry<R>)>> {
        let mut entry = self.unit.entry(offset)?;
        for _ in 0..8 {
            if !qualifier(entry.tag()) {
                break;
            }
            match self.reference(&entry, constants::DW_AT_type) {
                Some(next) => offset = next,
                None => return Ok(None),
            }
            entry = self.unit.entry(offset)?;
        }
        Ok(Some((offset, entry)))
    }

    fn enumeration(
        &self,
        offset: gimli::UnitOffset,
        next: Option<gimli::UnitOffset>,
        size: Option<u64>,
    ) -> gimli::Result<Option<Type>> {
        let (Some(next), Some(size)) = (next, size) else {
            return Ok(None);
        };
        // Only a base type is read for the values, so reading a type never
        // recurses, even for a broken enum whose values are of its own type.
        let base = match self.definition(next)? {
            Some((_, entry)) if entry.tag() == constants::DW_TAG_base_type => base(&entry),
            _ => None,
        };
        let Some(Type::Base(encoding, _)) = base else {
            return Ok(None);
        };
        // The names are looked up by the value as a number, so the values
        // must be integers. A `bool` or `char32_t` would be read as
        // something else, and is unavailable.
        let (signed, unsigned) = signedness(encoding);
        if !(signed || unsigned) {
            return Ok(None);
        }
        let mut values = Vec::new();
        let mut tree = self.unit.entries_tree(Some(offset))?;
        let mut children = tree.root()?.children();
        while let Some(child) = children.next()? {
            let child = child.entry();
            if child.tag() != constants::DW_TAG_enumerator {
                continue;
            }
            let value = child
                .attr(constants::DW_AT_const_value)
                .and_then(|a| integer(a, encoding));
            let name = match child.attr_value(constants::DW_AT_name) {
                Some(name) => self.string(name)?,
                None => return Ok(None),
            };
            match value {
                Some(value) => values.push((value, name)),
                None => return Ok(None),
            }
        }
        Ok(Some(Type::Enum(encoding, size, values)))
    }

    fn reference(
        &self,
        entry: &read::DebuggingInformationEntry<R>,
        name: constants::DwAt,
    ) -> Option<gimli::UnitOffset> {
        match entry.attr_value(name) {
            Some(AttributeValue::UnitRef(offset)) => Some(offset),
            _ => None,
        }
    }

    fn string(&self, value: AttributeValue<R>) -> gimli::Result<String> {
        Ok(self
            .unit
            .attr_string(value)?
            .to_string_lossy()?
            .into_owned())
    }
}

/// A `DW_TAG_base_type`'s type.
fn base(entry: &read::DebuggingInformationEntry<R>) -> Option<Type> {
    match (
        entry.attr_value(constants::DW_AT_encoding),
        byte_size(entry),
    ) {
        (_, Some(0)) => Some(Type::Unit),
        (Some(AttributeValue::Encoding(encoding)), Some(size)) => Some(Type::Base(encoding, size)),
        _ => None,
    }
}

fn byte_size(entry: &read::DebuggingInformationEntry<R>) -> Option<u64> {
    entry
        .attr(constants::DW_AT_byte_size)
        .and_then(|a| a.udata_value())
}

/// Whether a type is another type, as a typedef or with a qualifier.
fn qualifier(tag: constants::DwTag) -> bool {
    tag == constants::DW_TAG_typedef
        || tag == constants::DW_TAG_const_type
        || tag == constants::DW_TAG_volatile_type
}

/// An integer constant of an encoding: signed ones are sign-extended from
/// their form's size.
fn integer(attr: &read::Attribute<R>, encoding: constants::DwAte) -> Option<i64> {
    match signedness(encoding) {
        (true, _) => attr.sdata_value(),
        _ => attr.udata_value().and_then(|v| i64::try_from(v).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use constants::*;

    const ENCODING: gimli::Encoding = gimli::Encoding {
        format: gimli::Format::Dwarf32,
        version: 4,
        address_size: 4,
    };

    fn dwarf_expression(bytes: &[u8]) -> read::Expression<R> {
        read::Expression(R::new(bytes.into(), gimli::LittleEndian))
    }

    // `DW_OP_WASM_location` and `DW_OP_stack_value`.
    const WASM_LOCATION: u8 = 0xed;
    const STACK_VALUE: u8 = 0x9f;

    fn evaluate(bytes: &[u8]) -> Option<Place> {
        // Input local i is output local i + 1, and global 0 is global 1.
        let local = |i: u32| Some((i + 1, if i == 9 { ValType::I64 } else { ValType::I32 }));
        let global = |i: u32| (i == 0).then_some((1, ValType::I32));
        let indices = Indices {
            local: &local,
            global: &global,
            leaf: false,
        };
        let fb = [WASM_LOCATION, 0, 4, STACK_VALUE];
        let fb = frame_base(&dwarf_expression(&fb), ENCODING, &indices);
        place(&dwarf_expression(bytes), ENCODING, fb.as_deref(), &indices)
    }

    #[test]
    fn locations() {
        // `DW_OP_fbreg 64`.
        assert_eq!(
            evaluate(&[0x91, 0xc0, 0]),
            Some(Place::Memory("(locals[5].value>>>0)+64".into()))
        );
        assert_eq!(
            evaluate(&[WASM_LOCATION, 0, 9, STACK_VALUE]),
            Some(Place::Value("locals[10].value".into(), ValType::I64))
        );
        // Without `DW_OP_stack_value`, the local holds the address.
        assert_eq!(
            evaluate(&[WASM_LOCATION, 0, 2]),
            Some(Place::Memory("locals[3].value>>>0".into()))
        );
        // `DW_OP_plus_uconst 8`.
        assert_eq!(
            evaluate(&[WASM_LOCATION, 0, 2, 0x23, 8]),
            Some(Place::Memory("(locals[3].value>>>0)+8".into()))
        );
        assert_eq!(
            evaluate(&[WASM_LOCATION, 0, 2, 0x23, 8, STACK_VALUE]),
            Some(Place::Address("(locals[3].value>>>0)+8".into()))
        );
        // `DW_OP_fbreg 12, DW_OP_deref`.
        assert_eq!(
            evaluate(&[0x91, 12, 0x06]),
            Some(Place::Memory(
                "V.getUint32((locals[5].value>>>0)+12,true)".into()
            ))
        );
        // An i64 local isn't an address, and pieces and the operand stack
        // aren't read.
        assert_eq!(evaluate(&[WASM_LOCATION, 0, 9]), None);
        assert_eq!(evaluate(&[0x91, 0, 0x93, 4]), None);
        assert_eq!(evaluate(&[WASM_LOCATION, 2, 0, STACK_VALUE]), None);
    }

    #[test]
    fn stack_pointer_frame_base() {
        // `DW_OP_WASM_location 0x3 0`, with a 4-byte index.
        let e = dwarf_expression(&[WASM_LOCATION, 3, 0, 0, 0, 0, STACK_VALUE]);
        let local = |_| None;
        let global = |i: u32| (i == 0).then_some((1, ValType::I32));
        for (leaf, expected) in [(true, Some("globals[1].value>>>0")), (false, None)] {
            let indices = Indices {
                local: &local,
                global: &global,
                leaf,
            };
            assert_eq!(frame_base(&e, ENCODING, &indices).as_deref(), expected);
        }
    }

    #[test]
    fn values_in_locals() {
        let local = |wasm, ty: Type| expression(&Place::Value("locals[3].value".into(), wasm), &ty);
        let base = Type::Base;
        let cases = [
            (
                ValType::I32,
                base(DW_ATE_unsigned, 4),
                "locals[3].value>>>0",
            ),
            (
                ValType::I32,
                base(DW_ATE_signed, 1),
                "locals[3].value<<24>>24",
            ),
            (
                ValType::I64,
                base(DW_ATE_unsigned, 8),
                "BigInt.asUintN(64,locals[3].value)",
            ),
            (
                ValType::I32,
                base(DW_ATE_boolean, 1),
                "(locals[3].value&1)!==0",
            ),
            (ValType::I32, Type::Address, "locals[3].value>>>0"),
            (ValType::I64, Type::Unit, "({})"),
        ];
        for (wasm, ty, expected) in cases {
            assert_eq!(local(wasm, ty).as_deref(), Some(expected));
        }
        // Types that don't fit the local, and a 128-bit integer.
        assert_eq!(local(ValType::I32, base(DW_ATE_unsigned, 8)), None);
        assert_eq!(local(ValType::I64, base(DW_ATE_float, 8)), None);
        assert_eq!(local(ValType::I64, base(DW_ATE_signed, 16)), None);
    }

    /// The expression for a value of `ty` at memory address `A`, without
    /// the binding of `V` and `A`.
    fn at(ty: Type) -> Option<String> {
        let e = expression(&Place::Memory("X".into()), &ty)?;
        let e = e.strip_prefix("(V=>(A=>")?;
        let e = e.strip_suffix(")(X))(new DataView(memories[0].buffer))")?;
        Some(e.to_owned())
    }

    #[test]
    fn scalars_in_memory() {
        let base = Type::Base;
        let cases = [
            (base(DW_ATE_unsigned, 4), "V.getUint32(A,true)"),
            (
                base(DW_ATE_UTF, 4),
                "String.fromCodePoint(V.getUint32(A,true))",
            ),
            (base(DW_ATE_boolean, 1), "V.getUint8(A)!==0"),
            (
                base(DW_ATE_signed, 16),
                "(V.getBigUint64(A,true)|V.getBigInt64(A+8,true)<<64n)",
            ),
            (Type::Address, "V.getUint32(A,true)"),
        ];
        for (ty, expected) in cases {
            assert_eq!(at(ty).as_deref(), Some(expected));
        }
        assert_eq!(at(base(DW_ATE_float, 16)), None);
        let ordering = Type::Enum(
            DW_ATE_signed,
            1,
            vec![
                (-1, "Less".into()),
                (0, "Equal".into()),
                (1, "Greater".into()),
            ],
        );
        assert_eq!(
            at(ordering).as_deref(),
            Some("(v=>({\"-1\":\"Less\",\"0\":\"Equal\",\"1\":\"Greater\"})[v]??v)(V.getInt8(A))")
        );
        // A value in no local needs no `V`.
        let e = expression(
            &Place::Value("locals[0].value".into(), ValType::I32),
            &Type::Unit,
        );
        assert_eq!(e.as_deref(), Some("({})"));
    }
}
