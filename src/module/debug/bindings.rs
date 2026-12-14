//! The JavaScript expressions that read a variable's value in a paused Wasm
//! frame, for the bindings of [Scopes], from its DWARF location and type.
//!
//! A debugger evaluates them with V8's Wasm debug proxy: `locals[N].value`
//! is local `N` of the frame and `globals[N].value` is global `N` (a Number
//! for i32, f32 and f64, and a BigInt for i64), and `memories[0]` is the
//! memory that DWARF addresses point into. Indices are the emitted module's.
//! Expressions that read memory get a `DataView` of it as `V`. Values are
//! shown as Chrome DevTools previews them: Rust structs and enum variants
//! as objects whose class has the type's name, strings as strings, and
//! arrays, slices and vectors as arrays, of which the first 100 items are
//! read, and 1,000 in all for a variable. C and C++ pointers are shown as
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
    /// A pointer other than a Rust reference or `Box`, one past
    /// [`MAX_DEPTH`], or a reference to what can only be shown as an
    /// address: its address.
    Address,
    /// A Rust reference or `Box`, shown as what it points to.
    Reference(Box<Type>),
    /// A C-like enumeration of an integer type: each value with its name.
    Enum(constants::DwAte, u64, Vec<(i64, String)>),
    /// A fixed-size array: its element, their size, and their number.
    Array(Box<Type>, u64, u64),
    /// A slice or vector: the offsets of its pointer and length, and its
    /// element with their size.
    Slice(u64, u64, Box<Type>, u64),
    /// UTF-8 text, as in `&str` and `String`: the offsets of its pointer
    /// and length.
    Str(u64, u64),
    /// What a pointer at an offset points to, plus an offset, such as an
    /// `Rc`'s value.
    Indirect(u64, u64, Box<Type>),
    /// A struct or tuple: its name, and each field's name, offset and type.
    Struct(String, Vec<Field>),
    /// An enum with a `DW_TAG_variant_part`: the offset, encoding and size
    /// of its discriminant, and each variant's discriminant (none for the
    /// default), name and fields.
    Variants((u64, constants::DwAte, u64), Vec<Variant>),
}

/// A field's name, offset and type.
pub(crate) type Field = (String, u64, Type);

/// A variant's discriminant (none for the default), name and fields.
pub(crate) type Variant = (Option<i64>, String, Vec<Field>);

/// How many references are followed from a variable, through `&T`, `Box`,
/// `Rc` and the elements of slices and vectors. Fields and array elements
/// are read whatever their depth.
const MAX_DEPTH: usize = 2;

/// The most types that one variable's type is made of. A larger one is
/// unavailable. This bounds the size of its expression, except that a
/// C-like enum's expression has the names of all its values.
const MAX_TYPES: usize = 128;

/// The most items of an array, slice or vector that are read.
const MAX_ITEMS: u64 = 100;

/// The most items of arrays, slices and vectors that are read for one
/// variable, counting those of nested ones, so that nested arrays don't
/// multiply [`MAX_ITEMS`].
const MAX_ALL_ITEMS: u64 = 1000;

/// The longest text that is read, in bytes. Longer text ends in `…`.
const MAX_TEXT: u64 = 65536;

/// The most structs of one field, such as `NonNull` and `Unique`, that
/// are followed to the pointer of a Rust `String`, `Vec` or `Rc`.
const MAX_WRAPPERS: usize = 4;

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
            Type::Reference(to) => format!("(p=>{})({a})", render(to, "p")?),
            _ => return None,
        },
    };
    // Bind `c` once for every array.
    let e = match e.contains("c-=") {
        true => format!("(c=>{e})({MAX_ALL_ITEMS})"),
        false => e,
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
        Type::Reference(to) if wasm == ValType::I32 => {
            return Some(format!("(p=>{})({v}>>>0)", render(to, "p")?))
        }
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
    let at = |offset: u64| match offset {
        0 => a.to_owned(),
        o => format!("{a}+{o}"),
    };
    let u32_at = |offset| format!("V.getUint32({},true)", at(offset));
    Some(match ty {
        Type::Base(encoding, size) => scalar(*encoding, *size, a)?,
        Type::Unit => "({})".to_owned(),
        Type::Address => u32_at(0),
        Type::Reference(to) => format!("(p=>{})({})", render(to, "p")?, u32_at(0)),
        Type::Enum(encoding, size, values) => names(values, &scalar(*encoding, *size, a)?),
        Type::Array(element, size, count) => {
            let item = render(element, &format!("b+i*{size}"))?;
            let read = (*count).min(MAX_ITEMS);
            let items = items(&read.to_string(), &count.to_string(), &item);
            format!("(b=>{items})({a})")
        }
        Type::Slice(pointer, length, element, size) => {
            let item = render(element, &format!("p+i*{size}"))?;
            let items = items(&format!("n,{MAX_ITEMS}"), "n", &item);
            format!("((p,n)=>{items})({},{})", u32_at(*pointer), u32_at(*length))
        }
        // Cut on a character boundary, and invalid text throws. The bytes
        // are copied, since Chrome's `TextDecoder` doesn't take a view of
        // a `SharedArrayBuffer`, which a shared memory's buffer is.
        Type::Str(pointer, length) => format!(
            "((p,n)=>{{let m=Math.min(n,{MAX_TEXT});while(m<n&&m>0&&V.getUint8(p+m)>>6==2)m--;\
             let s=new TextDecoder(\"utf-8\",{{fatal:true}}).decode(new Uint8Array(V.buffer,p,m).slice());\
             return m<n?s+\"…\":s}})({},{})",
            u32_at(*pointer),
            u32_at(*length)
        ),
        Type::Indirect(pointer, offset, to) => {
            let p = match offset {
                0 => "p".to_owned(),
                o => format!("p+{o}"),
            };
            format!("(p=>{})({})", render(to, &p)?, u32_at(*pointer))
        }
        Type::Struct(name, fields) => format!("(a=>({}))({a})", object(name, fields)?),
        Type::Variants((offset, encoding, size), variants) => {
            let discriminant = match offset {
                0 => scalar(*encoding, *size, "a")?,
                o => scalar(*encoding, *size, &format!("a+{o}"))?,
            };
            // A discriminant that matches no variant, with no default, is
            // invalid: throw, so that it is unavailable.
            let mut body = "(()=>{throw 0})()".to_owned();
            if let Some((_, name, fields)) = variants.iter().find(|v| v.0.is_none()) {
                body = object(name, fields)?;
            }
            for (value, name, fields) in variants.iter().rev() {
                let Some(value) = value else {
                    continue;
                };
                let value = match *size >= 8 {
                    true => format!("{value}n"),
                    false => value.to_string(),
                };
                body = format!("d==={value}?{}:{body}", object(name, fields)?);
            }
            format!("(a=>(d=>{body})({discriminant}))({a})")
        }
    })
}

/// The items of an array of `length`, of which as many as the least of
/// `read` and `c`, the variable's items left to read, are read as `item`
/// of `i`. Past them, the array has holes up to its length.
fn items(read: &str, length: &str, item: &str) -> String {
    format!(
        "{{let k=Math.min({read},c);c-=k;\
         return Object.assign(Array.from({{length:k}},(_,i)=>{item}),{{length:{length}}})}}"
    )
}

/// An object of the fields at `a`, whose class DevTools shows as `name`.
fn object(name: &str, fields: &[Field]) -> Option<String> {
    let name = json_string(&class_name(name));
    let mut out = format!("{{__proto__:{{{name}:class{{}}}}[{name}].prototype");
    for (field, offset, ty) in fields {
        let at = match offset {
            0 => "a".to_owned(),
            o => format!("a+{o}"),
        };
        out.push_str(&format!(",{}:{}", json_string(field), render(ty, &at)?));
    }
    out.push('}');
    Some(out)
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

/// A type's name without the paths of `alloc`, `core` and `std`, which
/// make previews long.
fn class_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while !rest.is_empty() {
        let boundary = !out.ends_with(|c: char| c.is_alphanumeric() || c == '_');
        let std = ["alloc::", "core::", "std::"]
            .into_iter()
            .find(|p| boundary && rest.starts_with(p));
        let Some(std) = std else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        // Skip the crate and the modules after it.
        rest = &rest[std.len()..];
        while let Some(end) = rest.find("::") {
            let segment = &rest[..end];
            if segment.is_empty() || !segment.chars().all(|c| c.is_alphanumeric() || c == '_') {
                break;
            }
            rest = &rest[end + 2..];
        }
    }
    out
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
    let language = unit
        .entry(unit.header.root_offset())
        .ok()?
        .attr_value(constants::DW_AT_language);
    let types = Types {
        unit,
        rust: language == Some(AttributeValue::Language(constants::DW_LANG_Rust)),
        count: std::cell::Cell::new(0),
    };
    types.ty(offset, 0)
}

struct Types<'a> {
    unit: read::UnitRef<'a, R>,
    /// Whether the unit is Rust's.
    rust: bool,
    /// The types read so far.
    count: std::cell::Cell<usize>,
}

impl Types<'_> {
    /// The type at `offset`, `depth` references away from a variable's. One
    /// whose DWARF can't be read is unavailable, as one that isn't read is,
    /// so the types made of it are too, and a reference to it is an address.
    fn ty(&self, offset: gimli::UnitOffset, depth: usize) -> Option<Type> {
        self.read(offset, depth).ok().flatten()
    }

    fn read(&self, offset: gimli::UnitOffset, depth: usize) -> gimli::Result<Option<Type>> {
        // This also ends types that contain themselves, which DWARF from
        // Rust doesn't have but a broken one could.
        self.count.set(self.count.get() + 1);
        if self.count.get() > MAX_TYPES {
            return Ok(None);
        }
        let Some((offset, entry)) = self.definition(offset)? else {
            return Ok(None);
        };
        // A declaration, such as clang writes for a C++ class whose
        // definition is in another unit, has no members or values to read.
        if entry.attr_value(constants::DW_AT_declaration) == Some(AttributeValue::Flag(true)) {
            return Ok(None);
        }
        let name = match entry.attr_value(constants::DW_AT_name) {
            Some(name) => Some(self.string(name)?),
            None => None,
        };
        let size = byte_size(&entry);
        let next = self.reference(&entry, constants::DW_AT_type);
        Ok(match entry.tag() {
            constants::DW_TAG_base_type => base(&entry),
            constants::DW_TAG_pointer_type
            | constants::DW_TAG_reference_type
            | constants::DW_TAG_rvalue_reference_type => {
                let size = size.unwrap_or(u64::from(self.unit.encoding().address_size));
                // Only Rust's references and boxes point to a value. Other
                // pointers can be null or point to an array.
                let reference = self.rust
                    && name
                        .as_deref()
                        .is_some_and(|n| n.starts_with('&') || n.starts_with("alloc::boxed::Box<"));
                if size != 4 {
                    None
                } else if !reference || depth >= MAX_DEPTH {
                    Some(Type::Address)
                } else {
                    let to = match next {
                        Some(next) => self.ty(next, depth + 1),
                        None => None,
                    };
                    // What it points to can't be read, or is only an address,
                    // as a `Box` of a type that can't be read is: show this
                    // reference's own address, not one further along.
                    Some(match to {
                        None | Some(Type::Address) => Type::Address,
                        Some(to) => Type::Reference(Box::new(to)),
                    })
                }
            }
            constants::DW_TAG_enumeration_type => self.enumeration(offset, next, size)?,
            constants::DW_TAG_array_type => {
                let (Some(counts), Some(next)) = (self.counts(offset)?, next) else {
                    return Ok(None);
                };
                let Some((mut ty, mut size)) = self.sized(next, depth) else {
                    return Ok(None);
                };
                // Each dimension after the first is an array of the next.
                for count in counts.into_iter().rev() {
                    ty = Type::Array(Box::new(ty), size, count);
                    size = match size.checked_mul(count) {
                        Some(size) => size,
                        None => return Ok(None),
                    };
                }
                Some(ty)
            }
            constants::DW_TAG_structure_type => self.structure(offset, name, depth)?,
            _ => None,
        })
    }

    /// A type and its size.
    fn sized(&self, offset: gimli::UnitOffset, depth: usize) -> Option<(Type, u64)> {
        let size = self.size(offset, 0).ok()??;
        Some((self.ty(offset, depth)?, size))
    }

    /// The size of a type, which arrays and pointers don't record.
    fn size(&self, mut offset: gimli::UnitOffset, nesting: usize) -> gimli::Result<Option<u64>> {
        if nesting > 8 {
            return Ok(None);
        }
        for _ in 0..8 {
            let entry = self.unit.entry(offset)?;
            if let Some(size) = byte_size(&entry) {
                return Ok(Some(size));
            }
            let next = self.reference(&entry, constants::DW_AT_type);
            match entry.tag() {
                constants::DW_TAG_pointer_type
                | constants::DW_TAG_reference_type
                | constants::DW_TAG_rvalue_reference_type => {
                    return Ok(Some(u64::from(self.unit.encoding().address_size)))
                }
                constants::DW_TAG_array_type => {
                    let (Some(counts), Some(next)) = (self.counts(offset)?, next) else {
                        return Ok(None);
                    };
                    let size = self.size(next, nesting + 1)?;
                    return Ok(
                        size.and_then(|s| counts.iter().try_fold(s, |s, &c| s.checked_mul(c)))
                    );
                }
                tag if qualifier(tag) => match next {
                    Some(next) => offset = next,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The number of elements in each dimension of an array, which start at
    /// index 0.
    fn counts(&self, offset: gimli::UnitOffset) -> gimli::Result<Option<Vec<u64>>> {
        let mut counts = Vec::new();
        let mut tree = self.unit.entries_tree(Some(offset))?;
        let mut children = tree.root()?.children();
        while let Some(child) = children.next()? {
            let child = child.entry();
            if child.tag() != constants::DW_TAG_subrange_type {
                continue;
            }
            let lower = child.attr(constants::DW_AT_lower_bound);
            let count = child
                .attr(constants::DW_AT_count)
                .and_then(|a| a.udata_value());
            match count {
                Some(count) if lower.is_none_or(|l| l.udata_value() == Some(0)) => {
                    counts.push(count)
                }
                _ => return Ok(None),
            }
        }
        Ok((!counts.is_empty()).then_some(counts))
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
        let Some(Type::Base(encoding, _)) = self.ty(next, MAX_DEPTH) else {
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

    /// The members, template type parameters and variant part of a struct.
    fn children(&self, offset: gimli::UnitOffset) -> gimli::Result<Children> {
        let (mut members, mut parameters, mut variant_part) = (Vec::new(), Vec::new(), None);
        let mut tree = self.unit.entries_tree(Some(offset))?;
        let mut children = tree.root()?.children();
        while let Some(child) = children.next()? {
            let entry = child.entry();
            match entry.tag() {
                constants::DW_TAG_member => members.push(self.member(entry)?),
                // A base class is a member without a name, so the struct
                // isn't read.
                constants::DW_TAG_inheritance => members.push((None, None, None)),
                constants::DW_TAG_template_type_parameter => {
                    let name = match entry.attr_value(constants::DW_AT_name) {
                        Some(name) => self.string(name)?,
                        None => String::new(),
                    };
                    parameters.push((name, self.reference(entry, constants::DW_AT_type)));
                }
                constants::DW_TAG_variant_part => variant_part = Some(entry.offset()),
                _ => {}
            }
        }
        Ok((members, parameters, variant_part))
    }

    fn structure(
        &self,
        offset: gimli::UnitOffset,
        name: Option<String>,
        depth: usize,
    ) -> gimli::Result<Option<Type>> {
        let name = name.unwrap_or_default();
        let (members, parameters, variant_part) = self.children(offset)?;
        if let Some(variant_part) = variant_part {
            return self.variants(variant_part, depth);
        }
        // Rust's standard types are known by their names and layouts. Types
        // of other languages, and ones whose layouts aren't theirs, such as
        // a crate's own `String`, are structs like any other.
        if self.rust {
            let standard = self.standard(&name, &members, &parameters, depth);
            if let Ok(Some(ty)) = standard {
                return Ok(Some(ty));
            }
        }
        Ok(self
            .fields(&members, depth)?
            .map(|fields| Type::Struct(name, fields)))
    }

    /// The Rust standard type that a struct with this name, members and
    /// template type parameters is, if it is a string, slice, vector, cell
    /// or `Rc`.
    fn standard(
        &self,
        name: &str,
        members: &[Member],
        parameters: &[Parameter],
        depth: usize,
    ) -> gimli::Result<Option<Type>> {
        let parameter = |name: &str| parameters.iter().find(|p| p.0 == name).and_then(|p| p.1);
        let member = |name: &str| members.iter().find(|m| m.0.as_deref() == Some(name));
        // A field's offset and type, through nested members.
        let path = |names: &[&str]| -> gimli::Result<Option<(u64, gimli::UnitOffset)>> {
            let Some(&(_, Some(mut offset), Some(mut ty))) = member(names[0]) else {
                return Ok(None);
            };
            for name in &names[1..] {
                match self.find_member(ty, name)? {
                    Some((Some(o), Some(t))) => match offset.checked_add(o) {
                        Some(sum) => (offset, ty) = (sum, t),
                        None => return Ok(None),
                    },
                    _ => return Ok(None),
                }
            }
            Ok(Some((offset, ty)))
        };
        if name.starts_with('&') {
            let (Some(&(_, Some(p), Some(pointer))), Some(&(_, Some(l), _))) =
                (member("data_ptr"), member("length"))
            else {
                return Ok(None);
            };
            if name == "&str" || name == "&mut str" {
                return Ok(Some(Type::Str(p, l)));
            }
            // Past the depth limit, slices are structs of an address and a
            // length.
            if depth >= MAX_DEPTH {
                return Ok(None);
            }
            // The slice's pointer points to its elements.
            let element = match self.reference(&self.unit.entry(pointer)?, constants::DW_AT_type) {
                Some(element) => self.sized(element, depth + 1),
                None => None,
            };
            return Ok(element.map(|(e, size)| Type::Slice(p, l, Box::new(e), size)));
        }
        if name == "String" {
            let pointer = path(&["vec", "buf", "inner", "ptr"])?;
            let buffer = self.buffer(pointer, path(&["vec", "len"])?)?;
            return Ok(buffer.map(|(p, l)| Type::Str(p, l)));
        }
        // Past the depth limit, vectors and `Rc`s are structs of addresses.
        if name.starts_with("Vec<") && depth < MAX_DEPTH {
            let buffer = self.buffer(path(&["buf", "inner", "ptr"])?, path(&["len"])?)?;
            let element = match parameter("T") {
                Some(t) => self.sized(t, depth + 1),
                None => None,
            };
            return Ok(match (buffer, element) {
                (Some((p, l)), Some((e, size))) => Some(Type::Slice(p, l, Box::new(e), size)),
                _ => None,
            });
        }
        // These hold their value as it is, in their one member.
        if name.starts_with("Cell<") || name.starts_with("UnsafeCell<") {
            return Ok(match members {
                [(Some(field), Some(0), Some(value))] if field == "value" => self.ty(*value, depth),
                _ => None,
            });
        }
        if name.starts_with("Rc<") && depth < MAX_DEPTH {
            // `ptr` is or wraps a pointer to an `RcInner` with the value.
            let (Some((pointer, ty)), Some(t)) = (self.pointer(path(&["ptr"])?)?, parameter("T"))
            else {
                return Ok(None);
            };
            let inner = self.reference(&self.unit.entry(ty)?, constants::DW_AT_type);
            let value = match inner {
                Some(inner) => self.find_member(inner, "value")?.and_then(|m| m.0),
                None => None,
            };
            let to = self.ty(t, depth + 1);
            return Ok(match (value, to) {
                (Some(value), Some(to)) => Some(Type::Indirect(pointer, value, Box::new(to))),
                _ => None,
            });
        }
        Ok(None)
    }

    /// The offset and type of the pointer that a field at an offset is, or
    /// that it wraps in structs of one field, such as `NonNull` and
    /// `Unique`, whose layout std changes from one release to another.
    /// Zero-sized fields, such as `PhantomData`, don't count.
    fn pointer(
        &self,
        field: Option<(u64, gimli::UnitOffset)>,
    ) -> gimli::Result<Option<(u64, gimli::UnitOffset)>> {
        let Some((mut offset, mut ty)) = field else {
            return Ok(None);
        };
        for _ in 0..=MAX_WRAPPERS {
            let Some((at, entry)) = self.definition(ty)? else {
                return Ok(None);
            };
            match entry.tag() {
                constants::DW_TAG_pointer_type => {
                    let size = byte_size(&entry);
                    let size = size.unwrap_or(u64::from(self.unit.encoding().address_size));
                    return Ok((size == 4).then_some((offset, at)));
                }
                constants::DW_TAG_structure_type => {}
                _ => return Ok(None),
            }
            let (members, _, variant_part) = self.children(at)?;
            if variant_part.is_some() {
                return Ok(None);
            }
            let mut field = None;
            for (_, o, t) in members {
                let (Some(o), Some(t)) = (o, t) else {
                    return Ok(None);
                };
                if self.size(t, 0)? != Some(0) && field.replace((o, t)).is_some() {
                    return Ok(None);
                }
            }
            let Some((o, t)) = field else {
                return Ok(None);
            };
            match offset.checked_add(o) {
                Some(sum) => (offset, ty) = (sum, t),
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The offsets of the pointer and length of a `String`'s or `Vec`'s
    /// buffer, from its `RawVecInner`'s pointer field, which points to
    /// `u8` whatever the elements are, and a `usize` length.
    fn buffer(
        &self,
        pointer: Option<(u64, gimli::UnitOffset)>,
        length: Option<(u64, gimli::UnitOffset)>,
    ) -> gimli::Result<Option<(u64, u64)>> {
        let (Some((pointer, ty)), Some((length, length_ty))) = (self.pointer(pointer)?, length)
        else {
            return Ok(None);
        };
        let to_u8 = match self.reference(&self.unit.entry(ty)?, constants::DW_AT_type) {
            Some(to) => self.base_type(to)? == Some(Type::Base(constants::DW_ATE_unsigned, 1)),
            None => false,
        };
        let usize = Some(Type::Base(constants::DW_ATE_unsigned, 4));
        let read = to_u8 && self.base_type(length_ty)? == usize;
        Ok(read.then_some((pointer, length)))
    }

    /// The base type at `offset`, through typedefs and qualifiers.
    fn base_type(&self, offset: gimli::UnitOffset) -> gimli::Result<Option<Type>> {
        Ok(match self.definition(offset)? {
            Some((_, entry)) if entry.tag() == constants::DW_TAG_base_type => base(&entry),
            _ => None,
        })
    }

    /// Each member's field, or none if one can't be read, so that a struct
    /// is never shown as if it had fewer fields.
    fn fields(&self, members: &[Member], depth: usize) -> gimli::Result<Option<Vec<Field>>> {
        let mut fields = Vec::with_capacity(members.len());
        for (name, offset, ty) in members {
            let (Some(name), Some(offset), Some(ty)) = (name, offset, ty) else {
                return Ok(None);
            };
            let Some(ty) = self.ty(*ty, depth) else {
                return Ok(None);
            };
            fields.push((name.clone(), *offset, ty));
        }
        Ok(Some(fields))
    }

    /// An enum with data, from its `DW_TAG_variant_part`.
    fn variants(&self, offset: gimli::UnitOffset, depth: usize) -> gimli::Result<Option<Type>> {
        let part = self.unit.entry(offset)?;
        // The discriminant is a member of the enum, which `DW_AT_discr`
        // refers to.
        let Some(discr) = self.reference(&part, constants::DW_AT_discr) else {
            return Ok(None);
        };
        let discr = self.unit.entry(discr)?;
        let (_, discr_offset, discr_ty) = self.member(&discr)?;
        let discr_ty = match discr_ty {
            Some(t) => self.ty(t, MAX_DEPTH),
            None => None,
        };
        let (Some(discr_offset), Some(Type::Base(encoding, size))) = (discr_offset, discr_ty)
        else {
            return Ok(None);
        };
        let (signed, unsigned) = signedness(encoding);
        if !(signed || unsigned) || size > 8 {
            return Ok(None);
        }
        let mut variants = Vec::new();
        let mut tree = self.unit.entries_tree(Some(offset))?;
        let mut children = tree.root()?.children();
        while let Some(child) = children.next()? {
            if child.entry().tag() != constants::DW_TAG_variant {
                continue;
            }
            let variant = child.entry().clone();
            if variant.attr(constants::DW_AT_discr_list).is_some() {
                return Ok(None);
            }
            let value = match variant.attr(constants::DW_AT_discr_value) {
                Some(a) => match integer(a, encoding) {
                    Some(value) => Some(value),
                    None => return Ok(None),
                },
                None => None,
            };
            // Its one member is the variant's struct.
            let mut member = None;
            let mut grandchildren = child.children();
            while let Some(m) = grandchildren.next()? {
                if m.entry().tag() == constants::DW_TAG_member {
                    if member.is_some() {
                        return Ok(None);
                    }
                    member = Some(self.member(m.entry())?);
                }
            }
            let Some((Some(name), Some(at), Some(ty))) = member else {
                return Ok(None);
            };
            let Some(fields) = self.fields(&self.children(ty)?.0, depth)? else {
                return Ok(None);
            };
            // The variant's fields are relative to its member.
            let fields = fields
                .into_iter()
                .map(|(n, o, t)| Some((n, o.checked_add(at)?, t)));
            let Some(fields) = fields.collect() else {
                return Ok(None);
            };
            variants.push((value, name, fields));
        }
        if variants.iter().filter(|v| v.0.is_none()).count() > 1 {
            return Ok(None);
        }
        Ok(Some(Type::Variants(
            (discr_offset, encoding, size),
            variants,
        )))
    }

    /// A member's name, offset and type.
    fn member(&self, entry: &read::DebuggingInformationEntry<R>) -> gimli::Result<Member> {
        let name = match entry.attr_value(constants::DW_AT_name) {
            Some(name) => Some(self.string(name)?),
            None => None,
        };
        // A bit field is part of the bytes at its offset, so it isn't read.
        let bits = [
            constants::DW_AT_bit_size,
            constants::DW_AT_bit_offset,
            constants::DW_AT_data_bit_offset,
        ];
        let offset = entry
            .attr(constants::DW_AT_data_member_location)
            .and_then(|a| a.udata_value())
            .filter(|_| bits.iter().all(|&b| entry.attr(b).is_none()));
        Ok((name, offset, self.reference(entry, constants::DW_AT_type)))
    }

    /// The offset and type of the member `name` of the struct at `ty`,
    /// through typedefs.
    fn find_member(
        &self,
        ty: gimli::UnitOffset,
        name: &str,
    ) -> gimli::Result<Option<(Option<u64>, Option<gimli::UnitOffset>)>> {
        let mut tree = self.unit.entries_tree(Some(ty))?;
        let mut children = tree.root()?.children();
        while let Some(child) = children.next()? {
            let entry = child.entry();
            if entry.tag() == constants::DW_TAG_member {
                let (n, offset, ty) = self.member(entry)?;
                if n.as_deref() == Some(name) {
                    return Ok(Some((offset, ty)));
                }
            }
        }
        Ok(None)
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

/// A member's name, offset and type.
type Member = (Option<String>, Option<u64>, Option<gimli::UnitOffset>);

/// A template type parameter's name and type.
type Parameter = (String, Option<gimli::UnitOffset>);

/// A struct's members, template type parameters and variant part.
type Children = (Vec<Member>, Vec<Parameter>, Option<gimli::UnitOffset>);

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
        // Types that don't fit the local, a 128-bit integer, and a struct.
        assert_eq!(local(ValType::I32, base(DW_ATE_unsigned, 8)), None);
        assert_eq!(local(ValType::I64, base(DW_ATE_float, 8)), None);
        assert_eq!(local(ValType::I64, base(DW_ATE_signed, 16)), None);
        assert_eq!(
            local(ValType::I32, Type::Struct("S".into(), Vec::new())),
            None
        );
        // A reference reads what it points to.
        let to = Type::Reference(Box::new(base(DW_ATE_unsigned, 4)));
        assert_eq!(
            local(ValType::I32, to).as_deref(),
            Some(
                "(V=>(p=>V.getUint32(p,true))(locals[3].value>>>0))\
                 (new DataView(memories[0].buffer))"
            )
        );
    }

    /// The expression for a value of `ty` at memory address `A`, without
    /// the binding of `V` and `A`.
    fn at(ty: Type) -> Option<String> {
        let e = expression(&Place::Memory("X".into()), &ty)?;
        let e = e.strip_prefix("(V=>")?;
        let e = e.strip_suffix(")(new DataView(memories[0].buffer))")?;
        // Arrays also bind `c`.
        let e = e
            .strip_prefix("(c=>")
            .map_or(Some(e), |e| e.strip_suffix(")(1000)"))?;
        let e = e.strip_prefix("(A=>")?.strip_suffix(")(X)")?;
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

    #[test]
    fn rust_types() {
        let u32_ = || Type::Base(DW_ATE_unsigned, 4);
        let class =
            |name: &str| format!("__proto__:{{\"{name}\":class{{}}}}[\"{name}\"].prototype");
        // `struct Order { item: &str, quantity: u32 }`, with the fields in
        // the order rustc lays them out.
        let order = Type::Struct(
            "krate::Order".into(),
            vec![
                ("quantity".into(), 8, u32_()),
                ("item".into(), 0, Type::Str(0, 4)),
            ],
        );
        assert_eq!(
            at(order),
            Some(format!(
                "(a=>({{{},\"quantity\":V.getUint32(a+8,true),\"item\":((p,n)=>{{\
                 let m=Math.min(n,65536);while(m<n&&m>0&&V.getUint8(p+m)>>6==2)m--;\
                 let s=new TextDecoder(\"utf-8\",{{fatal:true}}).decode(new Uint8Array(V.buffer,p,m).slice());\
                 return m<n?s+\"…\":s}})(V.getUint32(a,true),V.getUint32(a+4,true))}}))(A)",
                class("krate::Order")
            ))
        );
        // Past 100 items, or the items left to read for the variable, the
        // rest are holes up to the length.
        let vec = Type::Slice(4, 8, Box::new(u32_()), 4);
        assert_eq!(
            at(vec).as_deref(),
            Some(
                "((p,n)=>{let k=Math.min(n,100,c);c-=k;\
                 return Object.assign(Array.from({length:k},(_,i)=>V.getUint32(p+i*4,true)),\
                 {length:n})})(V.getUint32(A+4,true),V.getUint32(A+8,true))"
            )
        );
        let u16_ = || Box::new(Type::Base(DW_ATE_unsigned, 2));
        let array = Type::Array(u16_(), 2, 3);
        assert_eq!(
            at(array).as_deref(),
            Some(
                "(b=>{let k=Math.min(3,c);c-=k;\
                 return Object.assign(Array.from({length:k},(_,i)=>V.getUint16(b+i*2,true)),\
                 {length:3})})(A)"
            )
        );
        let array = Type::Array(u16_(), 2, 1000);
        assert_eq!(
            at(array).as_deref(),
            Some(
                "(b=>{let k=Math.min(100,c);c-=k;\
                 return Object.assign(Array.from({length:k},(_,i)=>V.getUint16(b+i*2,true)),\
                 {length:1000})})(A)"
            )
        );
        let rc = Type::Indirect(0, 8, Box::new(u32_()));
        assert_eq!(
            at(rc).as_deref(),
            Some("(p=>V.getUint32(p+8,true))(V.getUint32(A,true))")
        );
        // `Option<&u32>`: `None` is 0, and `Some` is the default.
        let some = vec![("__0".into(), 0, Type::Reference(Box::new(u32_())))];
        let option = Type::Variants(
            (0, DW_ATE_unsigned, 4),
            vec![
                (Some(0), "None".into(), Vec::new()),
                (None, "Some".into(), some),
            ],
        );
        assert_eq!(
            at(option),
            Some(format!(
                "(a=>(d=>d===0?{{{}}}:{{{},\"__0\":(p=>V.getUint32(p,true))(V.getUint32(a,true))}})\
                 (V.getUint32(a,true)))(A)",
                class("None"),
                class("Some")
            ))
        );
        // Without a default, a discriminant that matches no variant throws.
        let ordering = Type::Variants(
            (8, DW_ATE_signed, 8),
            vec![(Some(-1), "A".into(), Vec::new())],
        );
        assert_eq!(
            at(ordering),
            Some(format!(
                "(a=>(d=>d===-1n?{{{}}}:(()=>{{throw 0}})())(V.getBigInt64(a+8,true)))(A)",
                class("A")
            ))
        );
    }

    #[test]
    fn class_names() {
        assert_eq!(
            class_name("core::option::Option<alloc::string::String>"),
            "Option<String>"
        );
        assert_eq!(class_name("krate::score::Score"), "krate::score::Score");
        assert_eq!(class_name("mycore::x"), "mycore::x");
    }
}
