//! The units of a module's DWARF by `.debug_info` offset, for references
//! from one unit's entries into another's (`DW_FORM_ref_addr`), which rustc
//! writes for a crate split into several codegen units.

use super::dwarf::{Files, UnitFiles, R};
use gimli::{constants, read, AttributeValue, DebugInfoOffset, Reader, UnitOffset};
use std::cell::OnceCell;
use std::ops::Deref;

/// A unit that entries are read from, and whether it is Rust's.
#[derive(Clone, Copy)]
pub(crate) struct Unit<'a> {
    pub unit: read::UnitRef<'a, R>,
    pub rust: bool,
    /// For a unit that a reference led into, the unit being walked, so
    /// that a reference back into it doesn't parse it a second time.
    walked: Option<(read::UnitRef<'a, R>, bool)>,
}

impl<'a> Deref for Unit<'a> {
    type Target = read::UnitRef<'a, R>;

    fn deref(&self) -> &Self::Target {
        &self.unit
    }
}

impl<'a> Unit<'a> {
    /// The unit being walked.
    pub(crate) fn walked(unit: read::UnitRef<'a, R>, rust: bool) -> Self {
        Unit {
            unit,
            rust,
            walked: None,
        }
    }

    pub(crate) fn string(&self, value: AttributeValue<R>) -> gimli::Result<String> {
        Ok(self.attr_string(value)?.to_string_lossy()?.into_owned())
    }
}

/// Whether a unit is Rust's.
pub(crate) fn rust(unit: read::UnitRef<R>) -> bool {
    let root = unit.entry(unit.header.root_offset());
    let language = root
        .ok()
        .and_then(|e| e.attr_value(constants::DW_AT_language));
    language == Some(AttributeValue::Language(constants::DW_LANG_Rust))
}

/// The units that references lead to, found the first time one leads out
/// of the unit it is in, and each parsed the first time one leads into it.
#[derive(Default)]
pub(crate) struct Units {
    index: OnceCell<Index>,
}

struct Index {
    /// Each unit's header, in `.debug_info` order.
    headers: Vec<read::UnitHeader<R>>,
    /// Each unit, if a reference led into it, unless it can't be read.
    units: Vec<OnceCell<Option<Parsed>>>,
}

struct Parsed {
    unit: read::Unit<R>,
    rust: bool,
    files: OnceCell<Option<UnitFiles>>,
}

impl Units {
    /// The entry that a reference in `from`'s entries points to: one in
    /// `from`, or with `DW_FORM_ref_addr`, in any unit. Other references,
    /// such as to type units or supplementary files, aren't followed.
    pub(crate) fn reference<'a>(
        &'a self,
        from: Unit<'a>,
        value: AttributeValue<R>,
    ) -> Option<(Unit<'a>, UnitOffset)> {
        match value {
            AttributeValue::UnitRef(offset) => Some((from, offset)),
            AttributeValue::DebugInfoRef(offset) => self.find(from, offset),
            _ => None,
        }
    }

    /// The entry at a `.debug_info` offset, which is in `from` or another
    /// unit. One outside every unit isn't found.
    pub(crate) fn find<'a>(
        &'a self,
        from: Unit<'a>,
        offset: DebugInfoOffset,
    ) -> Option<(Unit<'a>, UnitOffset)> {
        if let Some(at) = offset.to_unit_offset(&from.header) {
            return Some((from, at));
        }
        // The unit being walked is `from`, unless a reference led there.
        let walked = from.walked.unwrap_or((from.unit, from.rust));
        if let Some(at) = offset.to_unit_offset(&walked.0.header) {
            return Some((Unit::walked(walked.0, walked.1), at));
        }
        let dwarf = from.dwarf;
        let index = self.index.get_or_init(|| {
            #[cfg(test)]
            tests::INDEXED.with(|n| n.set(n.get() + 1));
            // Units after a header that can't be read aren't found.
            let mut headers = Vec::new();
            let mut iter = dwarf.units();
            while let Ok(Some(header)) = iter.next() {
                headers.push(header);
            }
            let units = headers.iter().map(|_| OnceCell::new()).collect();
            Index { headers, units }
        });
        let i = index
            .headers
            .partition_point(|h| h.offset().0 <= offset.0)
            .checked_sub(1)?;
        let header = &index.headers[i];
        let at = offset.to_unit_offset(header)?;
        let parsed = index.units[i].get_or_init(|| {
            let unit = dwarf.unit(header.clone()).ok()?;
            let rust = rust(unit.unit_ref(dwarf));
            let files = OnceCell::new();
            Some(Parsed { unit, rust, files })
        });
        let parsed = parsed.as_ref()?;
        let unit = parsed.unit.unit_ref(dwarf);
        let rust = parsed.rust;
        let walked = Some(walked);
        Some((Unit { unit, rust, walked }, at))
    }

    /// The files of a unit that `find` led into from another, read the
    /// first time they are needed.
    pub(crate) fn files<'a>(&'a self, unit: Unit<'a>) -> Option<Files<'a>> {
        let index = self.index.get()?;
        let offset = unit.header.offset();
        let i = index.headers.binary_search_by_key(&offset, |h| h.offset());
        let parsed = index.units[i.ok()?].get()?.as_ref()?;
        let files = parsed.files.get_or_init(|| {
            let unit = parsed.unit.unit_ref(unit.dwarf);
            UnitFiles::read(unit).ok().flatten()
        });
        files.as_ref().map(UnitFiles::files)
    }
}

#[cfg(test)]
mod tests {
    use crate::{FunctionBuilder, Module, ModuleConfig, ValType};
    use gimli::constants::*;
    use gimli::write::{
        Address, AttributeValue as Attr, DebugInfoRef, Dwarf, EndianVec, Expression, LineProgram,
        LineString, Sections, Unit,
    };
    use gimli::{Encoding, Format, LittleEndian};
    use std::cell::Cell;

    thread_local! {
        /// How many times units were indexed on this thread.
        pub(super) static INDEXED: Cell<usize> = const { Cell::new(0) };
    }

    /// A module whose function has a variable with its type in another
    /// unit, referred to with `DW_FORM_ref_addr`.
    fn cross_unit_module() -> Vec<u8> {
        let mut module = Module::default();
        let mut builder = FunctionBuilder::new(&mut module.types, &[ValType::I32], &[]);
        let x = module.locals.add(ValType::I32);
        builder.func_body().local_get(x).drop();
        let f = builder.finish(vec![x], &mut module.funcs);
        module.exports.add("f", f);
        let mut wasm = module.emit_wasm();
        let (mut section, mut body) = (0, 0..0);
        for payload in wasmparser::Parser::new(0).parse_all(&wasm) {
            match payload.unwrap() {
                wasmparser::Payload::CodeSectionStart { range, .. } => section = range.start,
                wasmparser::Payload::CodeSectionEntry(b) => body = b.range(),
                _ => {}
            }
        }
        let (start, end) = ((body.start - section) as u64, (body.end - section) as u64);

        let encoding = Encoding {
            format: Format::Dwarf32,
            version: 4,
            address_size: 4,
        };
        let string = |s: &str| LineString::String(s.into());
        let mut program = LineProgram::new(
            encoding,
            Default::default(),
            string("/work"),
            None,
            string("lib.rs"),
            None,
        );
        let dir = program.default_directory();
        let file = program.add_file(string("lib.rs"), dir, None);
        program.begin_sequence(Some(Address::Constant(start)));
        for (offset, line, prologue_end) in [(0, 1, false), (end - start - 1, 2, true)] {
            let row = program.row();
            (row.address_offset, row.file, row.line) = (offset, file, line);
            row.prologue_end = prologue_end;
            program.generate_row();
        }
        program.end_sequence(end - start);
        let mut dwarf = Dwarf::new();
        let code_unit = dwarf.units.add(Unit::new(encoding, program));
        let type_unit = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let unit = dwarf.units.get_mut(type_unit);
        let root = unit.root();
        unit.get_mut(root)
            .set(DW_AT_language, Attr::Language(DW_LANG_Rust));
        let u32_ = unit.add(root, DW_TAG_base_type);
        let ty = unit.get_mut(u32_);
        ty.set(DW_AT_name, Attr::String("u32".into()));
        ty.set(DW_AT_encoding, Attr::Encoding(DW_ATE_unsigned));
        ty.set(DW_AT_byte_size, Attr::Udata(4));
        let unit = dwarf.units.get_mut(code_unit);
        let root = unit.root();
        let entry = unit.get_mut(root);
        entry.set(DW_AT_language, Attr::Language(DW_LANG_Rust));
        entry.set(DW_AT_low_pc, Attr::Address(Address::Constant(0)));
        entry.set(DW_AT_stmt_list, Attr::LineProgramRef);
        let function = unit.add(root, DW_TAG_subprogram);
        let entry = unit.get_mut(function);
        entry.set(DW_AT_name, Attr::String("f".into()));
        entry.set(DW_AT_low_pc, Attr::Address(Address::Constant(start)));
        entry.set(DW_AT_high_pc, Attr::Udata(end - start));
        let variable = unit.add(function, DW_TAG_variable);
        let mut location = Expression::new();
        location.op_wasm_local(0);
        location.op(DW_OP_stack_value);
        let entry = unit.get_mut(variable);
        entry.set(DW_AT_name, Attr::String("x".into()));
        entry.set(DW_AT_location, Attr::Exprloc(location));
        let to = DebugInfoRef::Entry(type_unit, u32_);
        entry.set(DW_AT_type, Attr::DebugInfoRef(to));
        let mut sections = Sections::new(EndianVec::new(LittleEndian));
        dwarf.write(&mut sections).unwrap();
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
        wasm
    }

    /// How many times emitting the module with a source map, and with
    /// variables or not, indexed units.
    fn indexed(wasm: &[u8], variables: bool) -> usize {
        let mut config = ModuleConfig::new();
        config
            .generate_source_map(true)
            .source_map_variables(variables);
        let mut module = config.parse(wasm).unwrap();
        let before = INDEXED.with(Cell::get);
        let (_, map) = module.emit_wasm_with_source_map("x.map");
        assert!(map.is_some());
        INDEXED.with(Cell::get) - before
    }

    /// Without variables, references into other units aren't followed, so
    /// units are never indexed.
    #[test]
    fn units_are_indexed_only_with_variables() {
        let wasm = cross_unit_module();
        assert_eq!(indexed(&wasm, false), 0);
        assert_eq!(indexed(&wasm, true), 1);
    }
}
