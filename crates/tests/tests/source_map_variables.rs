//! With `source_map_variables`, the source map's Scopes list each function's
//! and lexical block's variables, and each range binds them to the
//! expressions that read them in a paused frame. These tests write a module
//! with DWARF the way rustc writes it at `debug = 2`, for a made-up crate
//! `krate`. The map is compared as text with `source_map/variables.txt`,
//! which `WALRUS_BLESS=1` rewrites, as are the others in `source_map/`.

use gimli::constants::*;
use gimli::write::{
    Address, AttributeValue as Attr, DebugInfoRef, DwarfUnit, EndianVec, Expression, LineProgram,
    LineString, Location, LocationList, Sections, Unit, UnitEntryId, UnitId, Writer,
};
use gimli::{DwAt, DwForm, DwTag, Encoding, Format, LineEncoding, LittleEndian};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;
use walrus::{Module, ModuleConfig};
use wasmparser::{KnownCustom, Name, Parser, Payload};

/// The module's functions, largest first so that walrus keeps their order:
/// each one's name, parameters, locals, and body before its padding of
/// `i32.const 0 drop` pairs.
const FUNCTIONS: [(&str, &str, &str, &str, usize); 7] = [
    (
        "run",
        "i32 i64",
        "f64 i32 i32",
        // The prologue moves the stack pointer into local 3, the frame
        // base, and stores `a` in the frame (instructions 0 to 6).
        "global.get 0 i32.const 32 i32.sub local.set 3 local.get 3 local.get 0 \
         i32.store offset=8 f64.const 1 local.set 2 local.get 0 local.set 4",
        12,
    ),
    ("id_u32", "i32", "i32", "local.get 0 local.set 1", 9),
    ("id_u64", "i64", "", "local.get 0 drop", 8),
    ("leaf", "i32", "", "", 7),
    ("calls", "i32", "", "local.get 0 call $leaf", 3),
    ("sets", "i32", "", "local.get 0 global.set 0", 2),
    ("bare", "i32", "", "", 1),
];
const RUN: usize = 0;
const ID_U32: usize = 1;
const ID_U64: usize = 2;
const LEAF: usize = 3;
const CALLS: usize = 4;
const SETS: usize = 5;
const BARE: usize = 6;

/// The start of a module's code section, and each function body's start,
/// instructions and end, relative to it as DWARF addresses are, and each
/// function's name, from a module without imports.
struct Code {
    section: u64,
    bodies: Vec<(u64, Vec<u64>, u64)>,
    names: HashMap<u32, String>,
}

impl Code {
    fn of(wasm: &[u8]) -> Code {
        let mut code = Code {
            section: 0,
            bodies: Vec::new(),
            names: HashMap::new(),
        };
        for payload in Parser::new(0).parse_all(wasm) {
            match payload.unwrap() {
                Payload::CodeSectionStart { range, .. } => code.section = range.start as u64,
                Payload::CustomSection(section) => {
                    if let KnownCustom::Name(names) = section.as_known() {
                        for name in names {
                            if let Name::Function(map) = name.unwrap() {
                                for naming in map {
                                    let naming = naming.unwrap();
                                    code.names.insert(naming.index, naming.name.to_owned());
                                }
                            }
                        }
                    }
                }
                Payload::CodeSectionEntry(body) => {
                    let at = |offset: usize| offset as u64 - code.section;
                    let mut ops = body.get_operators_reader().unwrap();
                    let mut instrs = Vec::new();
                    while !ops.eof() {
                        instrs.push(at(ops.read_with_offset().unwrap().1));
                    }
                    let range = body.range();
                    code.bodies.push((at(range.start), instrs, at(range.end)));
                }
                _ => {}
            }
        }
        code
    }

    /// A module offset as `f` and `f.end` for the start and end of function
    /// `f`'s body, and `f.i` for its instruction `i`.
    fn label(&self, offset: u64) -> String {
        let offset = offset - self.section;
        for (i, (start, instrs, end)) in self.bodies.iter().enumerate() {
            let name = &self.names[&(i as u32)];
            if offset == *start {
                return name.to_string();
            } else if offset == *end {
                return format!("{name}.end");
            } else if let Some(i) = instrs.iter().position(|&o| o == offset) {
                return format!("{name}.{i}");
            }
        }
        panic!("no instruction at {offset}")
    }
}

/// A location expression.
fn expression(build: impl FnOnce(&mut Expression)) -> Attr {
    let mut e = Expression::new();
    build(&mut e);
    Attr::Exprloc(e)
}

/// A value in a local.
fn local(index: u32) -> Expression {
    let mut e = Expression::new();
    e.op_wasm_local(index);
    e.op(DW_OP_stack_value);
    e
}

/// Writes the debugging information entries of the unit.
struct Entries<'a> {
    dwarf: &'a mut DwarfUnit,
    code: &'a Code,
    /// The file that entries are declared in.
    file: gimli::write::FileId,
    krate: UnitEntryId,
    /// Whether parameters and variables are written.
    variables: bool,
}

impl Entries<'_> {
    fn add(&mut self, parent: UnitEntryId, tag: DwTag, attrs: Vec<(DwAt, Attr)>) -> UnitEntryId {
        let id = self.dwarf.unit.add(parent, tag);
        for (name, value) in attrs {
            self.dwarf.unit.get_mut(id).set(name, value);
        }
        id
    }

    /// The code of function `f` from instruction `start` to `end`, where
    /// `end` past the last instruction is the end of the body.
    fn pc(&self, f: usize, start: usize, end: usize) -> Vec<(DwAt, Attr)> {
        let (body_start, instrs, body_end) = &self.code.bodies[f];
        let at = |i: usize| match i {
            0 => *body_start,
            i => instrs.get(i).copied().unwrap_or(*body_end),
        };
        vec![
            (DW_AT_low_pc, Attr::Address(Address::Constant(at(start)))),
            (DW_AT_high_pc, Attr::Udata(at(end) - at(start))),
        ]
    }

    /// The address of instruction `i` of function `f`.
    fn at(&self, f: usize, i: usize) -> Address {
        Address::Constant(self.code.bodies[f].1[i])
    }

    /// A subprogram with the body of function `f`, declared on `line`, with
    /// a frame base if given.
    fn function(
        &mut self,
        f: usize,
        name: &str,
        linkage_name: &str,
        line: u64,
        frame_base: Option<Attr>,
    ) -> UnitEntryId {
        let mut attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_linkage_name, Attr::String(linkage_name.into())),
            (DW_AT_decl_file, Attr::FileIndex(Some(self.file))),
            (DW_AT_decl_line, Attr::Udata(line)),
        ];
        attrs.extend(self.pc(f, 0, usize::MAX));
        attrs.extend(frame_base.map(|fb| (DW_AT_frame_base, fb)));
        let krate = self.krate;
        self.add(krate, DW_TAG_subprogram, attrs)
    }

    /// A variable, or with `parameter` a parameter, declared on `line`.
    fn variable(
        &mut self,
        parent: UnitEntryId,
        parameter: bool,
        name: &str,
        line: u64,
        ty: UnitEntryId,
        location: Attr,
    ) {
        if !self.variables {
            return;
        }
        let tag = match parameter {
            true => DW_TAG_formal_parameter,
            false => DW_TAG_variable,
        };
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_decl_file, Attr::FileIndex(Some(self.file))),
            (DW_AT_decl_line, Attr::Udata(line)),
            (DW_AT_type, Attr::UnitRef(ty)),
            (DW_AT_location, location),
        ];
        self.add(parent, tag, attrs);
    }

    fn block(&mut self, parent: UnitEntryId, f: usize, start: usize, end: usize) -> UnitEntryId {
        let attrs = self.pc(f, start, end);
        self.add(parent, DW_TAG_lexical_block, attrs)
    }
}

/// What the DWARF of the module is like.
#[derive(Clone, Copy)]
struct Fixture {
    version: u16,
    /// Whether it has parameters and variables.
    variables: bool,
    /// Whether it also has entries that can't be read, as `malformed`
    /// writes them.
    malformed: bool,
}

const FIXTURE: Fixture = Fixture {
    version: 4,
    variables: true,
    malformed: false,
};

/// The DWARF of the module whose code is `code`.
fn dwarf(code: &Code, fixture: Fixture) -> Sections<EndianVec<LittleEndian>> {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: fixture.version,
        address_size: 4,
    };
    let mut dwarf = DwarfUnit::new(encoding);
    let string = |s: &str| LineString::String(s.into());
    let (work, lib_rs) = (string("/work"), string("src/lib.rs"));
    let mut program = LineProgram::new(encoding, LineEncoding::default(), work, None, lib_rs, None);
    let src = program.add_directory(string("src"));
    let file = program.add_file(string("lib.rs"), src, None);
    // Files with no lines, which only declarations name.
    let leaf_rs = program.add_file(string("leaf.rs"), src, None);
    let calls_rs = program.add_file(string("calls.rs"), src, None);
    // Each function's rows: an instruction, its line, and whether the
    // prologue ends there.
    let rows: [&[(usize, u64, bool)]; 7] = [
        &[
            (0, 10, false),
            (7, 11, true),
            (11, 14, false),
            (14, 2, false),
            (18, 15, false),
            (30, 16, false),
        ],
        &[(0, 30, false), (2, 32, true)],
        &[(0, 30, true)],
        &[(0, 41, true)],
        &[(0, 51, true)],
        &[(0, 61, true)],
        // No prologue end.
        &[(0, 71, false)],
    ];
    for (f, (start, instrs, end)) in code.bodies.iter().enumerate() {
        program.begin_sequence(Some(Address::Constant(*start)));
        for &(i, line, prologue_end) in rows[f] {
            let row = program.row();
            row.address_offset = instrs[i] - start;
            (row.file, row.line, row.column) = (file, line, 5);
            row.prologue_end = prologue_end;
            program.generate_row();
        }
        program.end_sequence(end - start);
    }
    dwarf.unit.line_program = program;

    let root = dwarf.unit.root();
    let unit = dwarf.unit.get_mut(root);
    unit.set(DW_AT_name, Attr::String("src/lib.rs".into()));
    unit.set(DW_AT_comp_dir, Attr::String("/work".into()));
    unit.set(DW_AT_language, Attr::Language(DW_LANG_Rust));
    unit.set(DW_AT_low_pc, Attr::Address(Address::Constant(0)));
    unit.set(DW_AT_stmt_list, Attr::LineProgramRef);
    let krate = dwarf.unit.add(root, DW_TAG_namespace);
    let name = Attr::String("krate".into());
    dwarf.unit.get_mut(krate).set(DW_AT_name, name);
    let mut e = Entries {
        dwarf: &mut dwarf,
        code,
        file,
        krate,
        variables: fixture.variables,
    };

    let base = |e: &mut Entries, name: &str, encoding, size| {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_encoding, Attr::Encoding(encoding)),
            (DW_AT_byte_size, Attr::Udata(size)),
        ];
        e.add(root, DW_TAG_base_type, attrs)
    };
    let u32_ = base(&mut e, "u32", DW_ATE_unsigned, 4);
    let i32_ = base(&mut e, "i32", DW_ATE_signed, 4);
    let i64_ = base(&mut e, "i64", DW_ATE_signed, 8);
    let u64_ = base(&mut e, "u64", DW_ATE_unsigned, 8);
    let f64_ = base(&mut e, "f64", DW_ATE_float, 8);
    let i8_ = base(&mut e, "i8", DW_ATE_signed, 1);
    let attrs = vec![
        (DW_AT_name, Attr::String("&u32".into())),
        (DW_AT_type, Attr::UnitRef(u32_)),
    ];
    let ref_u32 = e.add(root, DW_TAG_pointer_type, attrs);
    // A struct with a member of each type, at its offset.
    let structure =
        |e: &mut Entries, parent, name: &str, size, members: &[(&str, u64, UnitEntryId)]| {
            let attrs = vec![
                (DW_AT_name, Attr::String(name.into())),
                (DW_AT_byte_size, Attr::Udata(size)),
            ];
            let id = e.add(parent, DW_TAG_structure_type, attrs);
            for &(name, offset, ty) in members {
                let attrs = vec![
                    (DW_AT_name, Attr::String(name.into())),
                    (DW_AT_type, Attr::UnitRef(ty)),
                    (DW_AT_data_member_location, Attr::Udata(offset)),
                ];
                e.add(id, DW_TAG_member, attrs);
            }
            id
        };
    let attrs = vec![
        (DW_AT_name, Attr::String("*const u8".into())),
        (DW_AT_type, Attr::UnitRef(i8_)),
    ];
    let ptr_u8 = e.add(root, DW_TAG_pointer_type, attrs);
    let str_ = structure(
        &mut e,
        root,
        "&str",
        8,
        &[("data_ptr", 0, ptr_u8), ("length", 4, u32_)],
    );
    // rustc puts `quantity` first.
    let fields = [("item", 4, str_), ("quantity", 0, u32_)];
    let order_ty = structure(&mut e, krate, "krate::Order", 12, &fields);
    // A member whose type isn't read, so neither is the struct.
    let attrs = vec![
        (DW_AT_name, Attr::String("Opaque".into())),
        (DW_AT_byte_size, Attr::Udata(4)),
    ];
    let opaque = e.add(krate, DW_TAG_union_type, attrs);
    let pair = structure(
        &mut e,
        krate,
        "krate::Pair",
        8,
        &[("a", 0, u32_), ("b", 4, opaque)],
    );
    // `[[u8; 2]; 2]`, whose array types have no size.
    let array = |e: &mut Entries, of, count| {
        let id = e.add(
            root,
            DW_TAG_array_type,
            vec![(DW_AT_type, Attr::UnitRef(of))],
        );
        let attrs = vec![(DW_AT_count, Attr::Udata(count))];
        e.add(id, DW_TAG_subrange_type, attrs);
        id
    };
    let u8_ = base(&mut e, "u8", DW_ATE_unsigned, 1);
    let row = array(&mut e, u8_, 2);
    let grid = array(&mut e, row, 2);
    // `&Line`, whose fields are structs, which are read whatever their
    // depth.
    let point = structure(
        &mut e,
        krate,
        "krate::Point",
        8,
        &[("x", 0, i32_), ("y", 4, i32_)],
    );
    let line = structure(
        &mut e,
        krate,
        "krate::Line",
        16,
        &[("a", 0, point), ("b", 8, point)],
    );
    let attrs = vec![
        (DW_AT_name, Attr::String("&krate::Line".into())),
        (DW_AT_type, Attr::UnitRef(line)),
    ];
    let line_ref = e.add(root, DW_TAG_pointer_type, attrs);
    // `&RefCell<i32>`, whose cells are read as their values.
    let isize_ = base(&mut e, "isize", DW_ATE_signed, 4);
    let cell = structure(&mut e, root, "Cell<isize>", 4, &[("value", 0, isize_)]);
    let unsafe_cell = structure(&mut e, root, "UnsafeCell<i32>", 4, &[("value", 0, i32_)]);
    let fields = [("borrow", 0, cell), ("value", 4, unsafe_cell)];
    let ref_cell = structure(&mut e, root, "RefCell<i32>", 8, &fields);
    let attrs = vec![
        (DW_AT_name, Attr::String("&RefCell<i32>".into())),
        (DW_AT_type, Attr::UnitRef(ref_cell)),
    ];
    let ref_cell_ref = e.add(root, DW_TAG_pointer_type, attrs);
    // A pointer without a name, as C's are, and a bit field as GCC writes
    // it, which aren't read.
    let attrs = vec![(DW_AT_type, Attr::UnitRef(i32_))];
    let unnamed = e.add(root, DW_TAG_pointer_type, attrs);
    let attrs = vec![
        (DW_AT_name, Attr::String("krate::Flags".into())),
        (DW_AT_byte_size, Attr::Udata(4)),
    ];
    let flags = e.add(krate, DW_TAG_structure_type, attrs);
    let attrs = vec![
        (DW_AT_name, Attr::String("on".into())),
        (DW_AT_type, Attr::UnitRef(u32_)),
        (DW_AT_data_member_location, Attr::Udata(0)),
        (DW_AT_bit_size, Attr::Udata(1)),
        (DW_AT_bit_offset, Attr::Udata(31)),
    ];
    e.add(flags, DW_TAG_member, attrs);
    // `[[u8; 1 << 40]; 1 << 40]` as one array type, whose size overflows.
    let attrs = vec![(DW_AT_type, Attr::UnitRef(u8_))];
    let huge = e.add(root, DW_TAG_array_type, attrs);
    for _ in 0..2 {
        let attrs = vec![(DW_AT_count, Attr::Udata(1 << 40))];
        e.add(huge, DW_TAG_subrange_type, attrs);
    }
    // `String`s and `Vec`s laid out as no std has yet: `RawVecInner`'s
    // pointer in one more struct of one field, which is read, and ending
    // in a `usize` or pointing to `u32`, which aren't, so they are structs.
    let usize_ = base(&mut e, "usize", DW_ATE_unsigned, 4);
    let pointer = |e: &mut Entries, name: &str, to| {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_type, Attr::UnitRef(to)),
        ];
        e.add(root, DW_TAG_pointer_type, attrs)
    };
    let vec_of = |e: &mut Entries, t, t_name: &str, ptr| {
        let fields = [("cap", 0, usize_), ("ptr", 4, ptr)];
        let inner = structure(e, root, "RawVecInner<Global>", 8, &fields);
        let raw = structure(e, root, "RawVec<Global>", 8, &[("inner", 0, inner)]);
        let fields = [("buf", 0, raw), ("len", 8, usize_)];
        let vec = structure(e, root, &format!("Vec<{t_name}, Global>"), 12, &fields);
        let attrs = vec![
            (DW_AT_name, Attr::String("T".into())),
            (DW_AT_type, Attr::UnitRef(t)),
        ];
        e.add(vec, DW_TAG_template_type_parameter, attrs);
        vec
    };
    let string_of = |e: &mut Entries, ptr| {
        let vec = vec_of(e, u8_, "u8", ptr);
        structure(e, root, "String", 12, &[("vec", 0, vec)])
    };
    let ptr_u8 = pointer(&mut e, "*const u8", u8_);
    let non_null = structure(&mut e, root, "NonNull<u8>", 4, &[("pointer", 0, ptr_u8)]);
    let phantom = structure(&mut e, root, "PhantomData<u8>", 0, &[]);
    let fields = [("pointer", 0, non_null), ("_marker", 4, phantom)];
    let unique = structure(&mut e, root, "Unique<u8>", 4, &fields);
    let extra = structure(&mut e, root, "Extra<u8>", 4, &[("unique", 0, unique)]);
    let text = string_of(&mut e, extra);
    let numbers = vec_of(&mut e, u32_, "u32", extra);
    let address = structure(&mut e, root, "Address", 4, &[("value", 0, usize_)]);
    let odd_text = string_of(&mut e, address);
    let ptr_u32 = pointer(&mut e, "*const u32", u32_);
    let non_null_u32 = structure(&mut e, root, "NonNull<u32>", 4, &[("pointer", 0, ptr_u32)]);
    let odd_numbers = vec_of(&mut e, u32_, "u32", non_null_u32);
    // `&Box<krate::Flags>`, whose box points to a struct that isn't read:
    // the reference's own address, not the box's.
    let flags_box = pointer(&mut e, "alloc::boxed::Box<krate::Flags>", flags);
    let boxed = pointer(&mut e, "&alloc::boxed::Box<krate::Flags>", flags_box);
    // `&[[[[u8; 100]; 100]; 100]; 100]`, whose items are read as far as
    // the variable's budget of items goes.
    let mut nested = u8_;
    for _ in 0..4 {
        nested = array(&mut e, nested, 100);
    }
    let nested = pointer(&mut e, "&[[[[u8; 100]; 100]; 100]; 100]", nested);
    // `Option<u32>`: a discriminant at 0, `None` is 0 and `Some` 1.
    let none = structure(&mut e, root, "None", 8, &[]);
    let some = structure(&mut e, root, "Some", 8, &[("__0", 4, u32_)]);
    let attrs = vec![
        (DW_AT_name, Attr::String("Option<u32>".into())),
        (DW_AT_byte_size, Attr::Udata(8)),
    ];
    let option = e.add(root, DW_TAG_structure_type, attrs);
    let part = e.add(option, DW_TAG_variant_part, Vec::new());
    let attrs = vec![
        (DW_AT_type, Attr::UnitRef(u32_)),
        (DW_AT_data_member_location, Attr::Udata(0)),
        (DW_AT_artificial, Attr::Flag(true)),
    ];
    let discr = e.add(part, DW_TAG_member, attrs);
    e.dwarf
        .unit
        .get_mut(part)
        .set(DW_AT_discr, Attr::UnitRef(discr));
    for (value, name, ty) in [(0, "None", none), (1, "Some", some)] {
        let variant = e.add(
            part,
            DW_TAG_variant,
            vec![(DW_AT_discr_value, Attr::Udata(value))],
        );
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_type, Attr::UnitRef(ty)),
            (DW_AT_data_member_location, Attr::Udata(0)),
        ];
        e.add(variant, DW_TAG_member, attrs);
    }
    let attrs = vec![
        (DW_AT_name, Attr::String("Ordering".into())),
        (DW_AT_type, Attr::UnitRef(i8_)),
        (DW_AT_byte_size, Attr::Udata(1)),
    ];
    let ordering = e.add(krate, DW_TAG_enumeration_type, attrs);
    for (name, value) in [("Less", -1), ("Equal", 0), ("Greater", 1)] {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_const_value, Attr::Sdata(value)),
        ];
        e.add(ordering, DW_TAG_enumerator, attrs);
    }
    // A C-like enum whose values are a `const` typedef of `u32`.
    let attrs = vec![
        (DW_AT_name, Attr::String("Repr".into())),
        (DW_AT_type, Attr::UnitRef(u32_)),
    ];
    let repr = e.add(root, DW_TAG_typedef, attrs);
    let attrs = vec![(DW_AT_type, Attr::UnitRef(repr))];
    let const_repr = e.add(root, DW_TAG_const_type, attrs);
    let attrs = vec![
        (DW_AT_name, Attr::String("Level".into())),
        (DW_AT_type, Attr::UnitRef(const_repr)),
        (DW_AT_byte_size, Attr::Udata(4)),
    ];
    let level = e.add(krate, DW_TAG_enumeration_type, attrs);
    for (name, value) in [("Low", 0), ("High", 1)] {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_const_value, Attr::Udata(value)),
        ];
        e.add(level, DW_TAG_enumerator, attrs);
    }
    // A broken enum whose values are of its own type.
    let attrs = vec![
        (DW_AT_name, Attr::String("Broken".into())),
        (DW_AT_byte_size, Attr::Udata(4)),
    ];
    let broken = e.add(krate, DW_TAG_enumeration_type, attrs);
    let own = Attr::UnitRef(broken);
    e.dwarf.unit.get_mut(broken).set(DW_AT_type, own);
    // C++ enums of `char32_t` and `bool`, as clang writes them, whose
    // values aren't integers, so they are unavailable, and one of
    // `unsigned char`, which is an integer.
    let enumeration = |e: &mut Entries, name: &str, base, size, values: &[(&str, u64)]| {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_type, Attr::UnitRef(base)),
            (DW_AT_byte_size, Attr::Udata(size)),
        ];
        let id = e.add(root, DW_TAG_enumeration_type, attrs);
        for &(name, value) in values {
            let attrs = vec![
                (DW_AT_name, Attr::String(name.into())),
                (DW_AT_const_value, Attr::Udata(value)),
            ];
            e.add(id, DW_TAG_enumerator, attrs);
        }
        id
    };
    let char32 = base(&mut e, "char32_t", DW_ATE_UTF, 4);
    let wide = enumeration(&mut e, "Wide", char32, 4, &[("A", 1), ("B", 2)]);
    let bool_ = base(&mut e, "bool", DW_ATE_boolean, 1);
    let flag = enumeration(&mut e, "Flag", bool_, 1, &[("No", 0), ("Yes", 1)]);
    let uchar = base(&mut e, "unsigned char", DW_ATE_unsigned_char, 1);
    let letter = enumeration(&mut e, "Letter", uchar, 1, &[("A", 97)]);

    // `square`, which is only inlined, and its parameter.
    let attrs = vec![
        (DW_AT_name, Attr::String("square".into())),
        (DW_AT_decl_file, Attr::FileIndex(Some(file))),
        (DW_AT_decl_line, Attr::Udata(2)),
        (DW_AT_inline, Attr::Inline(DW_INL_inlined)),
    ];
    let square = e.add(krate, DW_TAG_subprogram, attrs);
    let attrs = vec![
        (DW_AT_name, Attr::String("n".into())),
        (DW_AT_decl_file, Attr::FileIndex(Some(file))),
        (DW_AT_decl_line, Attr::Udata(2)),
        (DW_AT_type, Attr::UnitRef(u32_)),
    ];
    let n = e
        .variables
        .then(|| e.add(square, DW_TAG_formal_parameter, attrs));

    // `run`, with its frame base in local 3.
    let fb = Attr::Exprloc(local(3));
    let run = e.function(RUN, "run", "_RNvCsjC8j7CnY1Nh_5krate3run", 10, Some(fb));
    e.variable(run, true, "a", 10, u32_, Attr::Exprloc(local(0)));
    e.variable(run, true, "b", 10, i64_, Attr::Exprloc(local(1)));
    e.variable(run, false, "d", 11, f64_, Attr::Exprloc(local(2)));
    // In the frame, which is only set up after the prologue.
    let fbreg = |offset| expression(|e| e.op_fbreg(offset));
    e.variable(run, false, "early", 11, u32_, fbreg(8));
    // In local 0 and then in local 4: a location list.
    let mut list = LocationList(vec![
        Location::StartEnd {
            begin: e.at(RUN, 9),
            end: e.at(RUN, 13),
            data: local(0),
        },
        Location::StartEnd {
            begin: e.at(RUN, 13),
            end: e.at(RUN, 16),
            data: local(4),
        },
    ]);
    // In DWARF 5, also somewhere else where no other entry applies, which
    // isn't read.
    if fixture.version >= 5 {
        list.0.push(Location::DefaultLocation { data: local(1) });
    }
    let list = e.dwarf.unit.locations.add(list);
    e.variable(run, false, "v", 12, i32_, Attr::LocationListRef(list));
    // On the operand stack, which isn't read.
    let stack = expression(|e| {
        e.op_wasm_stack(0);
        e.op(DW_OP_stack_value)
    });
    e.variable(run, false, "op", 12, i32_, stack);
    e.variable(run, false, "order", 12, ordering, fbreg(12));
    // Declared in a file that only a later function's declaration names
    // otherwise, as a macro's variable can be.
    e.file = calls_rs;
    e.variable(run, false, "level", 12, level, fbreg(16));
    e.file = file;
    e.variable(run, false, "broken", 12, broken, fbreg(20));
    e.variable(run, false, "wide", 12, wide, fbreg(100));
    e.variable(run, false, "flag", 12, flag, fbreg(104));
    e.variable(run, false, "letter", 12, letter, fbreg(108));
    e.variable(run, false, "p", 12, ref_u32, Attr::Exprloc(local(0)));
    if fixture.malformed {
        malformed(&mut e, run, u32_);
    }
    // `let x` and a `let x` that shadows it.
    let outer = e.block(run, RUN, 7, 30);
    e.variable(outer, false, "x", 13, u32_, fbreg(8));
    let inner = e.block(outer, RUN, 11, 30);
    e.variable(inner, false, "x", 14, i32_, Attr::Exprloc(local(4)));
    // Structs and enums from rustc's DWARF, a struct that isn't read, and a
    // value in pieces, which isn't either.
    e.variable(inner, false, "order", 14, order_ty, fbreg(24));
    e.variable(inner, false, "maybe", 14, option, fbreg(40));
    e.variable(inner, false, "pair", 14, pair, fbreg(16));
    e.variable(inner, false, "grid", 14, grid, fbreg(48));
    e.variable(inner, false, "line", 14, line_ref, fbreg(52));
    e.variable(inner, false, "cell", 14, ref_cell_ref, fbreg(56));
    e.variable(inner, false, "ptr", 14, unnamed, fbreg(60));
    e.variable(inner, false, "flags", 14, flags, fbreg(64));
    e.variable(inner, false, "huge", 14, huge, fbreg(68));
    e.variable(inner, false, "text", 14, text, fbreg(112));
    e.variable(inner, false, "numbers", 14, numbers, fbreg(124));
    e.variable(inner, false, "odd_text", 14, odd_text, fbreg(136));
    e.variable(inner, false, "odd_numbers", 14, odd_numbers, fbreg(148));
    e.variable(inner, false, "boxed", 14, boxed, fbreg(160));
    e.variable(inner, false, "nested", 14, nested, Attr::Exprloc(local(0)));
    let pieces = expression(|e| {
        e.op_wasm_local(0);
        e.op_piece(4);
        e.op_wasm_local(4);
        e.op_piece(4);
    });
    e.variable(inner, false, "split", 14, u64_, pieces);
    let mut attrs = vec![
        (DW_AT_abstract_origin, Attr::UnitRef(square)),
        (DW_AT_call_file, Attr::FileIndex(Some(file))),
        (DW_AT_call_line, Attr::Udata(15)),
        (DW_AT_call_column, Attr::Udata(9)),
    ];
    attrs.extend(e.pc(RUN, 14, 18));
    let call = e.add(inner, DW_TAG_inlined_subroutine, attrs);
    if let Some(n) = n {
        let attrs = vec![
            (DW_AT_abstract_origin, Attr::UnitRef(n)),
            (DW_AT_location, Attr::Exprloc(local(4))),
        ];
        e.add(call, DW_TAG_formal_parameter, attrs);
    }

    // Two copies of `id`, with different variables, and the same block. The
    // `u64` copy has no frame base, so `w` is unavailable in it.
    let krate = e.krate;
    let mut frame_base = None;
    if fixture.malformed {
        // In a function with a frame base, and with a frame base of its
        // own that isn't read, a location list: `framed` is unavailable,
        // rather than read from the enclosing function's frame.
        let attrs = vec![
            (DW_AT_name, Attr::String("outer".into())),
            (DW_AT_frame_base, Attr::Exprloc(local(0))),
        ];
        e.krate = e.add(krate, DW_TAG_subprogram, attrs);
        let list = LocationList(vec![Location::StartEnd {
            begin: e.at(ID_U32, 0),
            end: e.at(ID_U32, 2),
            data: local(1),
        }]);
        frame_base = Some(Attr::LocationListRef(e.dwarf.unit.locations.add(list)));
    }
    let id = e.function(
        ID_U32,
        "id<u32>",
        "_RINvCsjC8j7CnY1Nh_5krate2idmEB2_",
        30,
        frame_base,
    );
    e.krate = krate;
    if fixture.malformed {
        e.variable(id, false, "framed", 31, u32_, fbreg(0));
    }
    e.variable(id, true, "t", 30, u32_, Attr::Exprloc(local(0)));
    e.variable(id, false, "u", 31, u32_, Attr::Exprloc(local(1)));
    let block = e.block(id, ID_U32, 2, usize::MAX);
    e.variable(block, false, "w", 32, u32_, Attr::Exprloc(local(1)));
    let id = e.function(
        ID_U64,
        "id<u64>",
        "_RINvCsjC8j7CnY1Nh_5krate2idyEB2_",
        30,
        None,
    );
    e.variable(id, true, "t", 30, u64_, Attr::Exprloc(local(0)));
    let block = e.block(id, ID_U64, 0, usize::MAX);
    e.variable(block, false, "w", 32, u64_, fbreg(0));

    // Frame bases and a variable in the stack pointer, which only has a
    // frame's own value in a function that calls nothing and writes no
    // globals. `leaf` and `calls` are declared in other files.
    let sp = || {
        expression(|e| {
            e.op_wasm_global(0);
            e.op(DW_OP_stack_value)
        })
    };
    e.file = leaf_rs;
    let leaf = e.function(
        LEAF,
        "leaf",
        "_RNvCsjC8j7CnY1Nh_5krate4leaf",
        40,
        Some(sp()),
    );
    e.variable(leaf, false, "k", 41, u32_, fbreg(-4));
    e.variable(leaf, false, "g", 41, u32_, sp());
    e.file = calls_rs;
    let calls = e.function(
        CALLS,
        "calls",
        "_RNvCsjC8j7CnY1Nh_5krate5calls",
        50,
        Some(sp()),
    );
    e.variable(calls, false, "k", 51, u32_, fbreg(-4));
    e.variable(calls, false, "g", 51, u32_, sp());
    e.file = file;
    let sets = e.function(
        SETS,
        "sets",
        "_RNvCsjC8j7CnY1Nh_5krate4sets",
        60,
        Some(sp()),
    );
    e.variable(sets, false, "k", 61, u32_, fbreg(-4));
    // A function whose line table has no prologue end.
    let bare = e.function(
        BARE,
        "bare",
        "_RNvCsjC8j7CnY1Nh_5krate4bare",
        70,
        Some(Attr::Exprloc(local(0))),
    );
    e.variable(bare, true, "n", 70, u32_, Attr::Exprloc(local(0)));

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections).unwrap();
    if fixture.malformed {
        // References outside the unit, offsets past the end of their
        // sections and a location list index past the end of the table.
        let forms = [
            (DW_AT_type, DW_FORM_data4, DW_FORM_ref4, 3),
            (DW_AT_abstract_origin, DW_FORM_data4, DW_FORM_ref4, 1),
            (DW_AT_location, DW_FORM_data4, DW_FORM_sec_offset, 1),
            (DW_AT_location, DW_FORM_udata, DW_FORM_loclistx, 1),
            (DW_AT_name, DW_FORM_data4, DW_FORM_strp, 1),
            (DW_AT_ranges, DW_FORM_data4, DW_FORM_sec_offset, 1),
        ];
        for (name, from, to, count) in forms {
            assert_eq!(set_form(&mut sections, name, from, to), count, "{name}");
        }
    }
    sections
}

/// A reference or offset far past the end of the unit and of every
/// section, which `set_form` makes one.
const BAD: u32 = 0x7fff_0000;

/// Variables of `run` whose DWARF can't be read, written as constants
/// that `set_form` turns into references and offsets past the end: each
/// one is unavailable, and the unnamed one and the one in a block whose
/// code can't be read aren't listed.
fn malformed(e: &mut Entries, run: UnitEntryId, u32_: UnitEntryId) {
    let file = e.file;
    let variable = |name: &str, attrs: &[(DwAt, Attr)]| {
        let mut all = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_decl_file, Attr::FileIndex(Some(file))),
            (DW_AT_decl_line, Attr::Udata(12)),
        ];
        all.extend(attrs.iter().cloned());
        all
    };
    let in_local = (DW_AT_location, Attr::Exprloc(local(0)));
    let attrs = variable(
        "bad_type",
        &[(DW_AT_type, Attr::Data4(BAD)), in_local.clone()],
    );
    e.add(run, DW_TAG_variable, attrs);
    let attrs = variable(
        "bad_origin",
        &[
            (DW_AT_type, Attr::UnitRef(u32_)),
            in_local.clone(),
            (DW_AT_abstract_origin, Attr::Data4(BAD)),
        ],
    );
    e.add(run, DW_TAG_variable, attrs);
    let ty = (DW_AT_type, Attr::UnitRef(u32_));
    let attrs = variable(
        "bad_list",
        &[ty.clone(), (DW_AT_location, Attr::Data4(BAD))],
    );
    e.add(run, DW_TAG_variable, attrs);
    let index = (DW_AT_location, Attr::Udata(BAD.into()));
    let attrs = variable("bad_index", &[ty.clone(), index]);
    e.add(run, DW_TAG_variable, attrs);
    let attrs = vec![(DW_AT_name, Attr::Data4(BAD)), ty, in_local];
    e.add(run, DW_TAG_variable, attrs);
    let attrs = vec![(DW_AT_ranges, Attr::Data4(BAD))];
    let block = e.add(run, DW_TAG_lexical_block, attrs);
    e.variable(block, false, "hidden", 12, u32_, Attr::Exprloc(local(0)));

    // Types whose DWARF can't be read: a struct with a member of one, an
    // enum with a variant of one, which are unavailable, and a reference to
    // one, which is its address. And an enum whose fields' offsets
    // overflow, which is unavailable too.
    let root = e.dwarf.unit.root();
    let named = |e: &mut Entries, parent, tag, name: &str, size| {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_byte_size, Attr::Udata(size)),
        ];
        e.add(parent, tag, attrs)
    };
    let member = |e: &mut Entries, parent, name: &str, ty, offset| {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_type, ty),
            (DW_AT_data_member_location, Attr::Udata(offset)),
        ];
        e.add(parent, DW_TAG_member, attrs)
    };
    let bad_member = named(e, root, DW_TAG_structure_type, "krate::BadMember", 8);
    member(e, bad_member, "a", Attr::UnitRef(u32_), 0);
    member(e, bad_member, "b", Attr::Data4(BAD), 4);
    // An enum with one variant, whose struct is `ty` at `offset`.
    let one_variant = |e: &mut Entries, name: &str, ty, offset| {
        let id = named(e, root, DW_TAG_structure_type, name, 8);
        let part = e.add(id, DW_TAG_variant_part, Vec::new());
        let discr = member(e, part, "", Attr::UnitRef(u32_), 0);
        e.dwarf
            .unit
            .get_mut(part)
            .set(DW_AT_discr, Attr::UnitRef(discr));
        let attrs = vec![(DW_AT_discr_value, Attr::Udata(0))];
        let variant = e.add(part, DW_TAG_variant, attrs);
        member(e, variant, "V", ty, offset);
        id
    };
    let bad_variant = one_variant(e, "krate::BadVariant", Attr::Data4(BAD), 0);
    let far = named(e, root, DW_TAG_structure_type, "Far", 8);
    member(e, far, "x", Attr::UnitRef(u32_), 4);
    let overflow = one_variant(e, "krate::Overflow", Attr::UnitRef(far), u64::MAX);
    let attrs = vec![
        (DW_AT_name, Attr::String("&krate::Bad".into())),
        (DW_AT_type, Attr::Data4(BAD)),
    ];
    let bad_ref = e.add(root, DW_TAG_pointer_type, attrs);
    let fbreg = |offset| expression(|e| e.op_fbreg(offset));
    e.variable(run, false, "bad_member", 12, bad_member, fbreg(72));
    e.variable(run, false, "bad_variant", 12, bad_variant, fbreg(80));
    e.variable(run, false, "overflow", 12, overflow, fbreg(88));
    e.variable(run, false, "bad_ref", 12, bad_ref, fbreg(96));
}

/// Sets the form of attribute `name` from `from` to `to` in the written
/// abbreviations, for DWARF that gimli doesn't write, and returns how many
/// it changed. Each value is a one-byte ULEB128.
fn set_form(
    sections: &mut Sections<EndianVec<LittleEndian>>,
    name: DwAt,
    from: DwForm,
    to: DwForm,
) -> usize {
    assert!(name.0 < 0x80 && from.0 < 0x80 && to.0 < 0x80);
    let abbrev = &mut sections.debug_abbrev.0;
    let pair = [name.0 as u8, from.0 as u8];
    let at: Vec<usize> = abbrev
        .slice()
        .windows(2)
        .enumerate()
        .filter(|(_, w)| *w == pair)
        .map(|(i, _)| i)
        .collect();
    for &i in &at {
        abbrev.write_at(i + 1, &[to.0 as u8]).unwrap();
    }
    at.len()
}

/// The module, with its DWARF.
fn parse(config: impl FnOnce(&mut ModuleConfig) -> &mut ModuleConfig) -> Module {
    parse_with(FIXTURE, config)
}

fn parse_with(
    fixture: Fixture,
    config: impl FnOnce(&mut ModuleConfig) -> &mut ModuleConfig,
) -> Module {
    parse_dwarf(|code| dwarf(code, fixture), config)
}

/// The module, with the DWARF that `dwarf` writes for its code.
fn parse_dwarf(
    dwarf: impl FnOnce(&Code) -> Sections<EndianVec<LittleEndian>>,
    config: impl FnOnce(&mut ModuleConfig) -> &mut ModuleConfig,
) -> Module {
    let funcs = FUNCTIONS.map(|(name, params, locals, body, pairs)| {
        let pad = " i32.const 0 drop".repeat(pairs);
        format!("(func ${name} (export \"{name}\") (param {params}) (local {locals}) {body}{pad})")
    });
    let module = format!(
        "(module (global (mut i32) (i32.const 1024)) (memory 1) {})",
        funcs.join(" ")
    );
    let mut wasm = wat::parse_str(module).unwrap();
    let sections = dwarf(&Code::of(&wasm));
    sections
        .for_each(|id, data| {
            if !data.slice().is_empty() {
                let (name, data) = (id.name().into(), data.slice().into());
                let section = wasm_encoder::CustomSection { name, data };
                wasm.push(wasm_encoder::SectionId::Custom as u8);
                wasm_encoder::Encode::encode(&section, &mut wasm);
            }
            Ok::<_, ()>(())
        })
        .unwrap();
    config(&mut ModuleConfig::new()).parse(&wasm).unwrap()
}

fn emit(mut module: Module) -> (Vec<u8>, String) {
    let (wasm, map) = module.emit_wasm_with_source_map("x.map");
    (wasm, map.unwrap())
}

#[test]
fn variables_follow_the_dwarf() {
    let (wasm, map) = emit(parse(|c| {
        c.generate_source_map(true).source_map_variables(true)
    }));
    let value: Value = serde_json::from_str(&map).unwrap();
    check(&print(&Code::of(&wasm), &value), "variables.txt");
    // The same map, from the DWARF that is written.
    let module = parse(|c| {
        c.generate_source_map(true)
            .source_map_variables(true)
            .generate_dwarf(true)
    });
    assert_eq!(emit(module).1, map);
}

/// A pause doesn't read 100 items of each of nested arrays, 10⁸ here, but
/// 1,000 items in all for the variable. It runs the expression in Node.js,
/// and is skipped where `node` isn't installed.
#[test]
fn nested_arrays_read_at_most_1000_items() {
    let (wasm, map) = emit(parse(|c| {
        c.generate_source_map(true).source_map_variables(true)
    }));
    let text = print(&Code::of(&wasm), &serde_json::from_str(&map).unwrap());
    let expression = text
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("nested = "))
        .unwrap();
    // With every local 0 and a zeroed memory: the items read, which are
    // the ones that aren't holes, and the lengths of the first arrays.
    let script = r#"
        const locals = Array.from({length: 8}, () => ({value: 0}));
        const memories = [{buffer: new ArrayBuffer(65536)}];
        const read = new Function("locals", "globals", "memories", "return " + process.argv[1]);
        const value = read(locals, [], memories);
        const count = a => Array.isArray(a) ? a.reduce((n, x) => n + 1 + count(x), 0) : 0;
        const lengths = [value, value[0], value[0][0], value[0][0][0], value[99]].map(a => a.length);
        console.log(JSON.stringify([count(value), lengths]));
    "#;
    let output = match std::process::Command::new("node")
        .args(["-e", script, expression])
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping nested_arrays_read_at_most_1000_items: node isn't installed");
            return;
        }
        Err(e) => panic!("cannot run node: {e}"),
    };
    assert!(output.status.success(), "{output:?}");
    let out: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(out, serde_json::json!([1000, [100, 100, 100, 100, 100]]));
}

/// Compares `text` with the file `name` in `source_map/`.
fn check(text: &str, name: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/source_map")
        .join(name);
    if std::env::var("WALRUS_BLESS").is_ok() {
        std::fs::write(&path, text).unwrap();
    }
    assert_eq!(text, std::fs::read_to_string(&path).unwrap());
}

/// clang's DWARF 5 refers to location lists by index, which gimli doesn't
/// write.
#[test]
fn dwarf5_location_lists_by_index() {
    let input = compiled("lists");
    let mut sections = HashMap::new();
    for payload in Parser::new(0).parse_all(&input) {
        if let Payload::CustomSection(section) = payload.unwrap() {
            sections.insert(section.name().to_owned(), section.data().to_vec());
        }
    }
    let dwarf = gimli::read::Dwarf::load(|id| {
        let data = sections.get(id.name()).map_or(&[][..], |d| d.as_slice());
        Ok::<_, gimli::Error>(gimli::EndianSlice::new(data, LittleEndian))
    })
    .unwrap();
    let unit = dwarf.unit(dwarf.units().next().unwrap().unwrap()).unwrap();
    let mut entries = unit.entries();
    let mut indexed = 0;
    while let Some(entry) = entries.next_dfs().unwrap() {
        let location = entry.attr_value(DW_AT_location);
        indexed += matches!(location, Some(gimli::AttributeValue::DebugLocListsIndex(_))) as usize;
    }
    assert_eq!(indexed, 2);

    check(&print_compiled(&input), "lists.txt");
}

/// The map of a module compiled with variables, as `print` gives it.
fn print_compiled(wasm: &[u8]) -> String {
    let mut config = ModuleConfig::new();
    config.generate_source_map(true).source_map_variables(true);
    let (wasm, map) = emit(config.parse(wasm).unwrap());
    let value: Value = serde_json::from_str(&map).unwrap();
    print(&Code::of(&wasm), &value)
}

/// The module `name.wasm` in `source_map/`, whose source beside it says
/// how it was built.
fn compiled(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/source_map");
    std::fs::read(path.join(name).with_extension("wasm")).unwrap()
}

/// Vectors, strings, `Rc`, slices, `Box`, enums with data, a niche, a 64-bit
/// discriminant and references past the depth limit, from rustc's DWARF,
/// and a crate's own `Cell` and `String`, which are structs like others.
#[test]
fn rust_types_from_rustc() {
    check(&print_compiled(&compiled("rust_types")), "rust_types.txt");
}

/// The same bindings from rustc 1.100, whose `RawVecInner` has a
/// `NonNull<u8>` where 1.99's has a `Unique<u8>`, as one example of std's
/// private layout changing. Only the lines of std's functions differ.
#[test]
fn rust_types_from_rustc_1_100() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/source_map/rust_types.txt");
    let expected = std::fs::read_to_string(path).unwrap();
    let text = print_compiled(&compiled("rust_types_1_100"));
    let ranges = |text: &str| text.split_once("\nranges\n").unwrap().1.to_owned();
    assert_eq!(ranges(&text), ranges(&expected));
}

/// C and C++ pointers are addresses, since they can be null or point to
/// arrays, and structs with bit fields or base classes are unavailable, as
/// are classes that only a declaration describes. A `Cell` template is a
/// struct like others, since only Rust's types are read by their names.
#[test]
fn cpp_types_from_clang() {
    check(&print_compiled(&compiled("cpp_types")), "cpp_types.txt");
}

#[test]
fn without_variables_the_map_is_the_same() {
    // As if the DWARF had no parameters and variables, whose declarations
    // name the sources in another order.
    let plain = emit(parse_with(
        Fixture {
            variables: false,
            ..FIXTURE
        },
        |c| c.generate_source_map(true),
    ));
    let sources = &serde_json::from_str::<Value>(&plain.1).unwrap()["sources"];
    let expected = [
        "/work/src/lib.rs",
        "/work/src/leaf.rs",
        "/work/src/calls.rs",
    ];
    assert_eq!(sources, &serde_json::json!(expected));
    let default = emit(parse(|c| c.generate_source_map(true)));
    assert_eq!(default, plain);
    let off = emit(parse(|c| {
        c.generate_source_map(true).source_map_variables(false)
    }));
    assert_eq!(off, plain);
    // Variables need Scopes.
    let no_scopes = emit(parse(|c| {
        c.generate_source_map(true).source_map_scopes(false)
    }));
    let both = emit(parse(|c| {
        c.generate_source_map(true)
            .source_map_scopes(false)
            .source_map_variables(true)
    }));
    assert_eq!(both, no_scopes);
    // And they don't change the code.
    let (wasm, _) = emit(parse(|c| {
        c.generate_source_map(true).source_map_variables(true)
    }));
    assert_eq!(wasm, plain.0);
}

/// Entries that can't be read make what they describe unavailable, and
/// leave the rest of the map as it is, rather than failing the emit.
#[test]
fn unreadable_variables_are_unavailable() {
    fn on(c: &mut ModuleConfig) -> &mut ModuleConfig {
        c.generate_source_map(true).source_map_variables(true)
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/source_map/variables.txt");
    let bad = [
        "bad_type",
        "bad_origin",
        "bad_list",
        "bad_index",
        "bad_member",
        "bad_variant",
        "overflow",
        "bad_ref",
    ];
    let expected = std::fs::read_to_string(path)
        .unwrap()
        .replace(
            "[a, b, d, early, v, op, order, level, broken, wide, flag, letter, p]",
            &format!(
                "[a, b, d, early, v, op, order, level, broken, wide, flag, letter, p, {}]",
                bad.join(", ")
            ),
        )
        .replace(
            "    p = -\n",
            &format!(
                "    p = -\n{}",
                bad.map(|b| format!("    {b} = -\n")).concat()
            ),
        )
        .replace(
            "    run.7 \n",
            "    bad_ref from run.7 (V=>(A=>V.getUint32(A,true))((locals[2].value>>>0)+96))\
             (new DataView(memories[0].buffer))\n    run.7 \n",
        )
        .replace("[t, u]", "[framed, t, u]")
        .replace("    t = -\n", "    framed = -\n    t = -\n");
    for version in [4, 5] {
        let fixture = Fixture {
            version,
            malformed: true,
            ..FIXTURE
        };
        let (wasm, map) = emit(parse_with(fixture, on));
        let text = print(&Code::of(&wasm), &serde_json::from_str(&map).unwrap());
        assert_eq!(text, expected, "DWARF {version}");
    }
    // Without variables, they aren't read.
    fn off(c: &mut ModuleConfig) -> &mut ModuleConfig {
        c.generate_source_map(true)
    }
    let fixture = Fixture {
        malformed: true,
        ..FIXTURE
    };
    assert_eq!(emit(parse_with(fixture, off)), emit(parse(off)));
}

/// DWARF 5 gives the same map, though `v`'s location list also has a
/// `DW_LLE_default_location`.
#[test]
fn dwarf5_gives_the_same_map() {
    fn on(c: &mut ModuleConfig) -> &mut ModuleConfig {
        c.generate_source_map(true).source_map_variables(true)
    }
    let dwarf4 = emit(parse(on));
    let fixture = Fixture {
        version: 5,
        ..FIXTURE
    };
    assert_eq!(emit(parse_with(fixture, on)), dwarf4);
}

/// The map's scopes, with each one's kind, variables and start and end
/// (1-based), and its ranges, with each one's bindings. Nesting is indented, offsets are `Code::label`s,
/// and a binding that changes within a range lists where it does.
fn print(code: &Code, map: &Value) -> String {
    let names = |i: u64| map["names"][i as usize].as_str().unwrap();
    // Each source's scopes in pre-order: the name and variables.
    let mut defined: Vec<Vec<(String, Vec<String>)>> = Vec::new();
    let mut out = String::new();
    for scopes in map["scopes"].as_array().unwrap() {
        out.push_str("scopes\n");
        let (mut name, mut kind, mut variable, mut depth) = (0, 0, 0, 0);
        let (mut flat, mut position) = (Vec::new(), (0, 0));
        for item in items(scopes.as_str().unwrap()) {
            // After B's flags, or C's tag: a line delta, then a column,
            // relative on the same line.
            if let [1 | 2, ..] = item[..] {
                let i = if item[0] == 1 { 2 } else { 1 };
                let base = if item[i] == 0 { position.1 } else { 0 };
                position = (position.0 + item[i], base + item[i + 1]);
            }
            let here = format!("{}:{}", position.0 + 1, position.1 + 1);
            match item[..] {
                // B: flags, line, column, name (flag 1), kind.
                [1, flags, _, _, ref rest @ ..] => {
                    let mut rest = rest.iter().map(|&v| signed(v));
                    let mut scope = String::new();
                    if flags & 1 != 0 {
                        name += rest.next().unwrap();
                        scope = names(name as u64).to_owned();
                    }
                    kind += rest.next().unwrap();
                    let frame = if flags & 4 != 0 { " frame" } else { "" };
                    depth += 1;
                    let indent = "  ".repeat(depth);
                    let kind = names(kind as u64);
                    writeln!(out, "{indent}{here} {kind} {scope}{frame}").unwrap();
                    flat.push((scope, Vec::new()));
                }
                // D: variables, relative to the last.
                [3, ref rest @ ..] => {
                    let scope: &mut (String, Vec<String>) = flat.last_mut().unwrap();
                    for &v in rest {
                        variable += signed(v);
                        scope.1.push(names(variable as u64).to_owned());
                    }
                    let indent = "  ".repeat(depth + 1);
                    writeln!(out, "{indent}[{}]", scope.1.join(", ")).unwrap();
                }
                [2, ..] => {
                    writeln!(out, "{}{here}", "  ".repeat(depth)).unwrap();
                    depth -= 1;
                }
                _ => panic!("unexpected scope item {item:?}"),
            }
        }
        defined.push(flat);
    }

    out.push_str("ranges\n");
    let binding = |b: u64| match b {
        0 => "-".to_owned(),
        b => names(b - 1).to_owned(),
    };
    for segment in map["ranges"].as_array().unwrap() {
        let (mut column, mut source, mut scope) = (0, 0, 0);
        let mut open: Vec<(u64, Vec<String>)> = Vec::new();
        for item in items(segment.as_str().unwrap()) {
            let indent = "  ".repeat(open.len());
            match item[..] {
                // E: flags, column, definition (flag 2); frame: flag 4.
                [4, flags, delta, ref definition @ ..] => {
                    column += delta;
                    let mut name = String::new();
                    let mut variables = Vec::new();
                    if let [source_delta, index] = *definition {
                        source += signed(source_delta);
                        scope = if source_delta == 0 {
                            scope + signed(index)
                        } else {
                            index as i64
                        };
                        (name, variables) = defined[source as usize][scope as usize].clone();
                    }
                    let frame = if flags & 4 != 0 { " frame" } else { "" };
                    writeln!(out, "  {indent}{} {name}{frame}", code.label(column)).unwrap();
                    open.push((column, variables));
                }
                // G: one binding per variable.
                [6, ref values @ ..] => {
                    let (_, variables) = open.last().unwrap();
                    assert_eq!(values.len(), variables.len());
                    for (variable, &value) in variables.iter().zip(values) {
                        writeln!(out, "  {indent}{variable} = {}", binding(value)).unwrap();
                    }
                }
                // H: a variable, then line, column and binding from the start.
                [7, variable, ref changes @ ..] => {
                    let (start, variables) = open.last().unwrap();
                    let mut at = *start;
                    let mut text = format!("  {indent}{} from", variables[variable as usize]);
                    for change in changes.chunks(3) {
                        assert_eq!(change[0], 0, "Wasm has one line");
                        at += change[1];
                        write!(text, " {} {}", code.label(at), binding(change[2])).unwrap();
                    }
                    writeln!(out, "{text}").unwrap();
                }
                [8, ..] => {}
                // F: column.
                [5, delta] => {
                    column += delta;
                    open.pop();
                    let indent = "  ".repeat(open.len());
                    writeln!(out, "  {indent}{}", code.label(column)).unwrap();
                }
                _ => panic!("unexpected range item {item:?}"),
            }
        }
    }
    out
}

/// The unsigned VLQs of each comma-separated item of `encoded`.
fn items(encoded: &str) -> Vec<Vec<u64>> {
    const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for item in encoded.split(',').filter(|i| !i.is_empty()) {
        let (mut values, mut value, mut shift) = (Vec::new(), 0, 0);
        for c in item.bytes() {
            let digit = BASE64.iter().position(|&b| b == c).unwrap() as u64;
            value |= (digit & 31) << shift;
            shift += 5;
            if digit & 32 == 0 {
                values.push(value);
                (value, shift) = (0, 0);
            }
        }
        out.push(values);
    }
    out
}

fn signed(value: u64) -> i64 {
    (value >> 1) as i64 * if value & 1 == 1 { -1 } else { 1 }
}

#[test]
fn replaced_locals_are_unavailable() {
    // As a pass might, move `id_u32`'s local 1 (`u` and `w`) to a new one.
    let mut module = parse(|c| c.generate_source_map(true).source_map_variables(true));
    let id = module.exports.get_func("id_u32").unwrap();
    let new = module.locals.add(walrus::ValType::I32);
    let func = module.funcs.get_mut(id).kind.unwrap_local_mut();
    let entry = func.entry_block();
    for (instr, _) in &mut func.block_mut(entry).instrs {
        match instr {
            walrus::ir::Instr::LocalSet(set) if set.local != new => set.local = new,
            _ => {}
        }
    }
    let (wasm, map) = emit(module);
    let text = print(&Code::of(&wasm), &serde_json::from_str(&map).unwrap());
    let id_u32 = text.split("  id_u32 ").nth(1).unwrap();
    let id_u32 = id_u32.split("  id_u64 ").next().unwrap();
    // `t` is still bound, and `u` and `w` aren't.
    assert!(
        id_u32.contains("t from id_u32.2 locals[0].value>>>0"),
        "{id_u32}"
    );
    assert!(
        id_u32.contains("u = -") && !id_u32.contains("u from"),
        "{id_u32}"
    );
    assert!(!id_u32.contains("w ="), "{id_u32}");
}

/// An entry of one of several units.
type Entry = (UnitId, UnitEntryId);

/// A reference from an entry of unit `from` to `to`: `DW_FORM_ref_addr` if
/// `to` is in another unit.
fn reference(from: UnitId, to: Entry) -> Attr {
    match from == to.0 {
        true => Attr::UnitRef(to.1),
        false => Attr::DebugInfoRef(DebugInfoRef::Entry(to.0, to.1)),
    }
}

/// Writes the entries of several units, which refer to each other's.
struct Units<'a> {
    dwarf: gimli::write::Dwarf,
    encoding: Encoding,
    code: &'a Code,
}

impl Units<'_> {
    /// A unit named `name` with `files`, and the rows of function `f` in its
    /// first file: its root, and its files.
    fn unit(
        &mut self,
        name: &str,
        files: &[&str],
        f: usize,
        rows: &[(usize, u64, bool)],
    ) -> (Entry, Vec<gimli::write::FileId>) {
        let string = |s: &str| LineString::String(s.into());
        let (work, lib_rs) = (string("/work"), string("src/lib.rs"));
        let line_encoding = LineEncoding::default();
        let mut program = LineProgram::new(self.encoding, line_encoding, work, None, lib_rs, None);
        let src = program.add_directory(string("src"));
        let files: Vec<_> = files
            .iter()
            .map(|f| program.add_file(string(f), src, None))
            .collect();
        let (start, instrs, end) = &self.code.bodies[f];
        program.begin_sequence(Some(Address::Constant(*start)));
        for &(i, line, prologue_end) in rows {
            let row = program.row();
            row.address_offset = instrs[i] - start;
            (row.file, row.line, row.column) = (files[0], line, 5);
            row.prologue_end = prologue_end;
            program.generate_row();
        }
        program.end_sequence(end - start);
        let id = self.dwarf.units.add(Unit::new(self.encoding, program));
        let root = (id, self.dwarf.units.get(id).root());
        self.set(root, DW_AT_name, Attr::String(name.into()));
        self.set(root, DW_AT_comp_dir, Attr::String("/work".into()));
        self.set(root, DW_AT_language, Attr::Language(DW_LANG_Rust));
        self.set(root, DW_AT_low_pc, Attr::Address(Address::Constant(0)));
        self.set(root, DW_AT_stmt_list, Attr::LineProgramRef);
        (root, files)
    }

    fn set(&mut self, (unit, entry): Entry, name: DwAt, value: Attr) {
        self.dwarf
            .units
            .get_mut(unit)
            .get_mut(entry)
            .set(name, value);
    }

    fn add(&mut self, parent: Entry, tag: DwTag, attrs: Vec<(DwAt, Attr)>) -> Entry {
        let id = (
            parent.0,
            self.dwarf.units.get_mut(parent.0).add(parent.1, tag),
        );
        for (name, value) in attrs {
            self.set(id, name, value);
        }
        id
    }

    /// An entry with a name and, if given, a type.
    fn named(&mut self, parent: Entry, tag: DwTag, name: &str, ty: Option<Entry>) -> Entry {
        let mut attrs = vec![(DW_AT_name, Attr::String(name.into()))];
        attrs.extend(ty.map(|ty| (DW_AT_type, reference(parent.0, ty))));
        self.add(parent, tag, attrs)
    }

    fn base(&mut self, root: Entry, name: &str, encoding: gimli::DwAte, size: u64) -> Entry {
        let id = self.named(root, DW_TAG_base_type, name, None);
        self.set(id, DW_AT_encoding, Attr::Encoding(encoding));
        self.set(id, DW_AT_byte_size, Attr::Udata(size));
        id
    }

    /// A struct with a member of each type, at its offset.
    fn structure(
        &mut self,
        root: Entry,
        name: &str,
        size: u64,
        members: &[(&str, u64, Entry)],
    ) -> Entry {
        let id = self.named(root, DW_TAG_structure_type, name, None);
        self.set(id, DW_AT_byte_size, Attr::Udata(size));
        for &(name, offset, ty) in members {
            self.member(id, name, offset, ty);
        }
        id
    }

    fn member(&mut self, parent: Entry, name: &str, offset: u64, ty: Entry) -> Entry {
        let id = self.named(parent, DW_TAG_member, name, Some(ty));
        self.set(id, DW_AT_data_member_location, Attr::Udata(offset));
        id
    }

    /// The code of function `f` from instruction `start` to `end`, where
    /// `end` past the last instruction is the end of the body.
    fn pc(&self, f: usize, start: usize, end: usize) -> Vec<(DwAt, Attr)> {
        let (body_start, instrs, body_end) = &self.code.bodies[f];
        let at = |i: usize| match i {
            0 => *body_start,
            i => instrs.get(i).copied().unwrap_or(*body_end),
        };
        vec![
            (DW_AT_low_pc, Attr::Address(Address::Constant(at(start)))),
            (DW_AT_high_pc, Attr::Udata(at(end) - at(start))),
        ]
    }
}

/// Written as constants that `cross_unit_dwarf` turns into
/// `DW_FORM_ref_addr` references into unit 1's header and to the null entry
/// at its end.
const IN_HEADER: u32 = 0x7ffe_0001;
const NULL_ENTRY: u32 = 0x7ffe_0002;

/// The DWARF of a crate split into two codegen units, which refer to each
/// other's entries as rustc's do. Unit 0 has `run`, whose types are partly
/// in unit 1, and an inlined call of `square`, which unit 1 has, declared
/// in a file only unit 1's line table names. Unit 1 has `id<u32>`, with a
/// parameter whose type is in unit 0, and another call of `square`.
fn cross_unit_dwarf(code: &Code, fixture: Fixture) -> Sections<EndianVec<LittleEndian>> {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: fixture.version,
        address_size: 4,
    };
    let mut u = Units {
        dwarf: gimli::write::Dwarf::new(),
        encoding,
        code,
    };
    let rows = [
        (0, 10, false),
        (7, 11, true),
        (14, 12, false),
        (18, 13, false),
    ];
    let (root0, files0) = u.unit("src/lib.rs/@/krate.cgu.0", &["lib.rs"], RUN, &rows);
    let rows = [(0, 30, false), (2, 32, true)];
    let names = ["lib.rs", "square.rs"];
    let (root1, files1) = u.unit("src/lib.rs/@/krate.cgu.1", &names, ID_U32, &rows);
    let krate0 = u.named(root0, DW_TAG_namespace, "krate", None);
    let krate1 = u.named(root1, DW_TAG_namespace, "krate", None);

    // Unit 1's types, which unit 0's refer to.
    let u32_ = u.base(root1, "u32", DW_ATE_unsigned, 4);
    let u8_ = u.base(root1, "u8", DW_ATE_unsigned, 1);
    let usize_ = u.base(root1, "usize", DW_ATE_unsigned, 4);
    let ptr_u8 = u.named(root1, DW_TAG_pointer_type, "*const u8", Some(u8_));
    let non_null = u.structure(root1, "NonNull<u8>", 4, &[("pointer", 0, ptr_u8)]);
    let fields = [("cap", 0, usize_), ("ptr", 4, non_null)];
    let inner = u.structure(root1, "RawVecInner<Global>", 8, &fields);
    let raw_u32 = u.structure(root1, "RawVec<u32, Global>", 8, &[("inner", 0, inner)]);
    let some = u.structure(root1, "Some", 8, &[("__0", 4, u32_)]);

    // Unit 0's types: a member, a pointee, an array's elements, an enum's
    // discriminant and variant, and a template type parameter in unit 1.
    let u64_ = u.base(root0, "u64", DW_ATE_unsigned, 8);
    let fields = [("quantity", 0, u32_), ("id", 8, u64_)];
    let order = u.structure(root0, "krate::Order", 16, &fields);
    let ref_u32 = u.named(root0, DW_TAG_pointer_type, "&u32", Some(u32_));
    let pair = u.add(
        root0,
        DW_TAG_array_type,
        vec![(DW_AT_type, reference(root0.0, u8_))],
    );
    u.add(
        pair,
        DW_TAG_subrange_type,
        vec![(DW_AT_count, Attr::Udata(2))],
    );
    let option = u.structure(root0, "Option<u32>", 8, &[]);
    let part = u.add(option, DW_TAG_variant_part, Vec::new());
    let discr = u.member(part, "", 0, u32_);
    u.set(discr, DW_AT_artificial, Attr::Flag(true));
    u.set(part, DW_AT_discr, Attr::UnitRef(discr.1));
    let none = u.structure(root0, "None", 8, &[]);
    for (value, name, ty) in [(0, "None", none), (1, "Some", some)] {
        let variant = u.add(
            part,
            DW_TAG_variant,
            vec![(DW_AT_discr_value, Attr::Udata(value))],
        );
        u.member(variant, name, 0, ty);
    }
    // A `String` whose `RawVecInner` is in unit 1, as std's are when rustc
    // splits a crate, and a `Vec` whose `RawVec` is.
    let vec_of = |u: &mut Units, name: &str, t, buf| {
        let vec = u.structure(root0, name, 12, &[("buf", 0, buf), ("len", 8, usize_)]);
        u.named(vec, DW_TAG_template_type_parameter, "T", Some(t));
        vec
    };
    let raw_u8 = u.structure(root0, "RawVec<u8, Global>", 8, &[("inner", 0, inner)]);
    let vec_u8 = vec_of(&mut u, "Vec<u8, Global>", u8_, raw_u8);
    let string = u.structure(root0, "String", 12, &[("vec", 0, vec_u8)]);
    let numbers = vec_of(&mut u, "Vec<u32, Global>", u32_, raw_u32);
    // A struct that contains itself through a struct in unit 1, which isn't
    // read.
    let node = u.structure(root0, "krate::Node", 4, &[]);
    let back = u.structure(root1, "krate::Back", 4, &[("node", 0, node)]);
    u.member(node, "next", 0, back);

    // `square`, which is only inlined, and its parameter, declared in unit
    // 1's `square.rs`.
    let decl = |line| {
        vec![
            (DW_AT_decl_file, Attr::FileIndex(Some(files1[1]))),
            (DW_AT_decl_line, Attr::Udata(line)),
        ]
    };
    let square = u.named(krate1, DW_TAG_subprogram, "square", None);
    let n = u.named(square, DW_TAG_formal_parameter, "n", Some(u32_));
    for (id, attrs) in [(square, decl(2)), (n, decl(2))] {
        for (name, value) in attrs {
            u.set(id, name, value);
        }
    }
    u.set(square, DW_AT_inline, Attr::Inline(DW_INL_inlined));

    // A function with its frame base in local 3, declared in its unit's
    // first file.
    let file = |unit: UnitId| match unit == root0.0 {
        true => files0[0],
        false => files1[0],
    };
    let function = |u: &mut Units, parent: Entry, f, name: &str, line| {
        let id = u.named(parent, DW_TAG_subprogram, name, None);
        let mut attrs = vec![
            (DW_AT_decl_file, Attr::FileIndex(Some(file(parent.0)))),
            (DW_AT_decl_line, Attr::Udata(line)),
            (DW_AT_frame_base, Attr::Exprloc(local(3))),
        ];
        attrs.extend(u.pc(f, 0, usize::MAX));
        for (name, value) in attrs {
            u.set(id, name, value);
        }
        id
    };
    let variable = |u: &mut Units, parent: Entry, name: &str, ty: Attr, location| {
        if fixture.variables {
            let attrs = vec![
                (DW_AT_name, Attr::String(name.into())),
                (DW_AT_decl_file, Attr::FileIndex(Some(file(parent.0)))),
                (DW_AT_decl_line, Attr::Udata(12)),
                (DW_AT_type, ty),
                (DW_AT_location, location),
            ];
            u.add(parent, DW_TAG_variable, attrs);
        }
    };
    // An inlined call of `square` over `code`, with `n` in a local.
    let call = |u: &mut Units, parent: Entry, (f, start, end), line, n_local| {
        let mut attrs = vec![
            (DW_AT_abstract_origin, reference(parent.0, square)),
            (DW_AT_call_file, Attr::FileIndex(Some(file(parent.0)))),
            (DW_AT_call_line, Attr::Udata(line)),
            (DW_AT_call_column, Attr::Udata(9)),
        ];
        attrs.extend(u.pc(f, start, end));
        let call = u.add(parent, DW_TAG_inlined_subroutine, attrs);
        if fixture.variables {
            let attrs = vec![
                (DW_AT_abstract_origin, reference(parent.0, n)),
                (DW_AT_location, Attr::Exprloc(local(n_local))),
            ];
            u.add(call, DW_TAG_formal_parameter, attrs);
        }
    };
    let fbreg = |offset| expression(|e| e.op_fbreg(offset));
    let in_local = || Attr::Exprloc(local(0));

    let run = function(&mut u, krate0, RUN, "run", 10);
    let to = |ty| reference(run.0, ty);
    // A variable whose own type is in unit 1.
    variable(&mut u, run, "count", to(u32_), in_local());
    variable(&mut u, run, "order", to(order), fbreg(8));
    variable(&mut u, run, "p", to(ref_u32), in_local());
    variable(&mut u, run, "pair", to(pair), fbreg(24));
    variable(&mut u, run, "maybe", to(option), fbreg(28));
    variable(&mut u, run, "text", to(string), fbreg(36));
    variable(&mut u, run, "numbers", to(numbers), fbreg(48));
    variable(&mut u, run, "node", to(node), fbreg(60));
    if fixture.malformed {
        // References past the end of `.debug_info`, into a unit's header
        // and to a null entry, which aren't read, and an origin past the
        // end, without which the type isn't known.
        variable(&mut u, run, "far", Attr::Data4(BAD), in_local());
        variable(&mut u, run, "in_header", Attr::Data4(IN_HEADER), in_local());
        variable(&mut u, run, "null", Attr::Data4(NULL_ENTRY), in_local());
        let attrs = vec![
            (DW_AT_name, Attr::String("lost".into())),
            (DW_AT_type, to(u32_)),
            (DW_AT_location, in_local()),
            (DW_AT_abstract_origin, Attr::Data4(BAD)),
        ];
        u.add(run, DW_TAG_variable, attrs);
    }
    call(&mut u, run, (RUN, 14, 18), 15, 4);

    // Unit 1's function, with a parameter whose type is in unit 0, which
    // comes before it, and a call of `square` in its own unit.
    let id = function(&mut u, krate1, ID_U32, "id<u32>", 30);
    let address_in_local = expression(|e| e.op_wasm_local(0));
    variable(&mut u, id, "t", reference(id.0, order), address_in_local);
    call(&mut u, id, (ID_U32, 2, 6), 31, 1);

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    u.dwarf.write(&mut sections).unwrap();
    if fixture.malformed {
        for (name, count) in [(DW_AT_type, 1), (DW_AT_abstract_origin, 1)] {
            let changed = set_form(&mut sections, name, DW_FORM_data4, DW_FORM_ref_addr);
            assert_eq!(changed, count, "{name}");
        }
        // Unit 1's header, and the null entry that ends its children.
        let info = gimli::read::DebugInfo::new(sections.debug_info.slice(), LittleEndian);
        let header = info.units().nth(1).unwrap().unwrap();
        let start = header.offset().0 as u32;
        let end = start + header.length_including_self() as u32;
        for (constant, offset) in [(IN_HEADER, start + 4), (NULL_ENTRY, end - 1)] {
            let info = &mut sections.debug_info;
            let bytes = constant.to_le_bytes();
            let at = info.slice().windows(4).position(|w| w == bytes).unwrap();
            info.write_at(at, &offset.to_le_bytes()).unwrap();
        }
    }
    sections
}

const CROSS_UNIT: Fixture = Fixture {
    version: 4,
    variables: true,
    malformed: true,
};

/// Types, abstract origins and declarations in another unit are read from
/// it, whether it comes before or after the unit that refers to it, and
/// references that lead nowhere make what they describe unavailable. The
/// two calls of `square` list one `n` only if its declaration, in a file
/// that only unit 1 names, is read the same from both units.
#[test]
fn references_into_other_units() {
    fn on(c: &mut ModuleConfig) -> &mut ModuleConfig {
        c.generate_source_map(true).source_map_variables(true)
    }
    let map = |fixture: Fixture, config: fn(&mut ModuleConfig) -> &mut ModuleConfig| {
        emit(parse_dwarf(|code| cross_unit_dwarf(code, fixture), config))
    };
    let (wasm, cross_unit) = map(CROSS_UNIT, on);
    let value: Value = serde_json::from_str(&cross_unit).unwrap();
    check(&print(&Code::of(&wasm), &value), "cross_unit.txt");
    // DWARF 5 gives the same map.
    let dwarf5 = Fixture {
        version: 5,
        ..CROSS_UNIT
    };
    assert_eq!(map(dwarf5, on).1, cross_unit);
    // So does the DWARF that is written, which walrus can't convert with
    // the references that lead nowhere.
    fn written(c: &mut ModuleConfig) -> &mut ModuleConfig {
        on(c).generate_dwarf(true)
    }
    let readable = Fixture {
        malformed: false,
        ..CROSS_UNIT
    };
    assert_eq!(map(readable, written).1, map(readable, on).1);
}

/// The DWARF of a Rust unit whose `run` has variables of types in a C unit,
/// which has no code: a `String` with a member of the Rust unit's `Vec<u8>`,
/// and a pointer named as Rust's references are. The Rust unit has the same
/// two types of its own.
fn other_language_dwarf(code: &Code) -> Sections<EndianVec<LittleEndian>> {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 4,
    };
    let mut u = Units {
        dwarf: gimli::write::Dwarf::new(),
        encoding,
        code,
    };
    let rows = [(0, 10, false), (7, 11, true)];
    let (root0, files0) = u.unit("src/lib.rs/@/krate.cgu.0", &["lib.rs"], RUN, &rows);
    let c = u.dwarf.units.add(Unit::new(encoding, LineProgram::none()));
    let root1 = (c, u.dwarf.units.get(c).root());
    u.set(root1, DW_AT_name, Attr::String("wrapper.c".into()));
    u.set(root1, DW_AT_language, Attr::Language(DW_LANG_C11));

    let u8_ = u.base(root0, "u8", DW_ATE_unsigned, 1);
    let u32_ = u.base(root0, "u32", DW_ATE_unsigned, 4);
    let usize_ = u.base(root0, "usize", DW_ATE_unsigned, 4);
    let ptr_u8 = u.named(root0, DW_TAG_pointer_type, "*const u8", Some(u8_));
    let non_null = u.structure(root0, "NonNull<u8>", 4, &[("pointer", 0, ptr_u8)]);
    let fields = [("cap", 0, usize_), ("ptr", 4, non_null)];
    let inner = u.structure(root0, "RawVecInner<Global>", 8, &fields);
    let raw = u.structure(root0, "RawVec<u8, Global>", 8, &[("inner", 0, inner)]);
    let fields = [("buf", 0, raw), ("len", 8, usize_)];
    let vec = u.structure(root0, "Vec<u8, Global>", 12, &fields);
    u.named(vec, DW_TAG_template_type_parameter, "T", Some(u8_));
    let string = u.structure(root0, "String", 12, &[("vec", 0, vec)]);
    let ref_u32 = u.named(root0, DW_TAG_pointer_type, "&u32", Some(u32_));
    let c_string = u.structure(root1, "String", 12, &[("vec", 0, vec)]);
    let c_ref_u32 = u.named(root1, DW_TAG_pointer_type, "&u32", Some(u32_));

    let krate = u.named(root0, DW_TAG_namespace, "krate", None);
    let mut attrs = vec![
        (DW_AT_name, Attr::String("run".into())),
        (DW_AT_decl_file, Attr::FileIndex(Some(files0[0]))),
        (DW_AT_decl_line, Attr::Udata(10)),
        (DW_AT_frame_base, Attr::Exprloc(local(3))),
    ];
    attrs.extend(u.pc(RUN, 0, usize::MAX));
    let run = u.add(krate, DW_TAG_subprogram, attrs);
    let fbreg = |offset| expression(|e| e.op_fbreg(offset));
    let in_local = || Attr::Exprloc(local(0));
    let variables = [
        ("text", string, fbreg(8)),
        ("r", ref_u32, in_local()),
        ("c_text", c_string, fbreg(20)),
        ("c_r", c_ref_u32, in_local()),
    ];
    for (name, ty, location) in variables {
        let attrs = vec![
            (DW_AT_name, Attr::String(name.into())),
            (DW_AT_decl_file, Attr::FileIndex(Some(files0[0]))),
            (DW_AT_decl_line, Attr::Udata(11)),
            (DW_AT_type, reference(run.0, ty)),
            (DW_AT_location, location),
        ];
        u.add(run, DW_TAG_variable, attrs);
    }
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    u.dwarf.write(&mut sections).unwrap();
    sections
}

/// A type in a unit of another language is read as that language's, also
/// from a Rust variable: a pointer is an address, and a struct named as one
/// of Rust's standard types is a struct. The Rust unit's own types keep
/// Rust's reading, also as a member of the other unit's struct.
#[test]
fn types_in_units_of_other_languages() {
    let module = parse_dwarf(other_language_dwarf, |c| {
        c.generate_source_map(true).source_map_variables(true)
    });
    let (wasm, map) = emit(module);
    let value: Value = serde_json::from_str(&map).unwrap();
    check(&print(&Code::of(&wasm), &value), "cross_unit_language.txt");
}

/// Without variables, references into other units aren't followed, and the
/// map is the same as without the variables.
#[test]
fn references_into_other_units_without_variables() {
    fn off(c: &mut ModuleConfig) -> &mut ModuleConfig {
        c.generate_source_map(true)
    }
    let map = |fixture| emit(parse_dwarf(|code| cross_unit_dwarf(code, fixture), off));
    let without = Fixture {
        variables: false,
        malformed: false,
        ..CROSS_UNIT
    };
    assert_eq!(map(CROSS_UNIT), map(without));
}
