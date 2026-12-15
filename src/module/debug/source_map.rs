//! Builds a source map of the emitted module: the `mappings` from the lines
//! of its DWARF line tables at the addresses they were emitted to, and the
//! [Scopes] of functions and inlined calls from its debugging information
//! entries, with the emitted code of their address ranges.
//!
//! In a source map of a Wasm module, the whole module is generated line 0 and
//! a generated column is a byte offset in the module.
//!
//! [Scopes]: https://tc39.es/ecma426/branch/proposal-scopes/

use super::bindings::{self, Type};
use super::dwarf::{self, CodeMap, Files, Line, R};
use super::scopes::{self, FunctionNames};
use super::units::{self, Unit, Units};
use crate::{FunctionId, ValType};
use gimli::write::FileId;
use gimli::{read, AttributeValue};
use std::collections::HashMap;
use std::rc::Rc;

/// A source location as DWARF writes it: a source index, a 1-based line and
/// a 1-based column, where column 0 is the start of the line.
pub(crate) type Location = (usize, u64, u64);

/// A `DW_TAG_subprogram`: a function in the source.
#[derive(Default)]
pub(crate) struct FunctionEntry {
    /// `DW_AT_name`, under the namespaces the entry is in.
    pub name: Option<String>,
    pub linkage_name: Option<String>,
    pub decl_file: Option<usize>,
    pub decl_line: Option<u64>,
    /// `DW_AT_abstract_origin` or `DW_AT_specification`.
    pub origin: Option<usize>,
}

/// A `DW_TAG_subprogram` or `DW_TAG_inlined_subroutine` that has code, or
/// with variables, a `DW_TAG_lexical_block` in one.
pub(crate) struct CodeEntry {
    /// The `.debug_info` offset of the entry that describes the function:
    /// the subprogram itself, or the inlined subroutine's abstract origin.
    /// A lexical block has its function's.
    pub function: usize,
    /// Whether this is a subprogram, which is a function of its own in the
    /// module rather than one inlined into it.
    pub subprogram: bool,
    /// Whether this is a lexical block.
    pub block: bool,
    /// Sorted, disjoint module offset ranges of its code.
    pub ranges: Vec<(u64, u64)>,
    /// `DW_AT_call_file`, `DW_AT_call_line` and `DW_AT_call_column`.
    pub call: Option<Location>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub depth: usize,
}

/// A `DW_TAG_formal_parameter` or `DW_TAG_variable`.
pub(crate) struct Variable {
    pub name: String,
    /// `DW_AT_decl_file` as a source index, and `DW_AT_decl_line`, which
    /// copies of one function's variable share.
    pub decl: (Option<usize>, Option<u64>),
    /// Sorted, disjoint module offset ranges, each with the expression that
    /// reads the variable's value there.
    pub bindings: Vec<(u64, u64, Rc<str>)>,
}

/// The emitted index and type of the input module's locals and globals.
pub(crate) struct Emitted<'a> {
    /// Takes the input function, the output function the code is in, and
    /// the input local index.
    pub local: &'a dyn Fn(FunctionId, FunctionId, u32) -> Option<(u32, ValType)>,
    /// Takes the input global index.
    pub global: &'a dyn Fn(u32) -> Option<(u32, ValType)>,
    /// Whether an output function makes no calls and writes no globals.
    pub leaf: &'a dyn Fn(FunctionId) -> bool,
}

/// A source map, built from the lines of each unit and, with Scopes, the
/// debugging information entries.
pub(crate) struct SourceMap<'a> {
    /// The module offset of the code section's contents, which DWARF
    /// addresses are relative to.
    code_start: u64,
    /// How to name functions, if the map has Scopes.
    naming: Option<&'a dyn FunctionNames>,
    /// The emitted locals and globals, if the Scopes have variables.
    emitted: Option<&'a Emitted<'a>>,
    pub sources: Vec<String>,
    source_indices: HashMap<String, usize>,
    /// Each line's module offset and location, if it has one.
    pub rows: Vec<(u64, Option<Location>)>,
    pub functions: HashMap<usize, FunctionEntry>,
    pub code: Vec<CodeEntry>,
    /// With variables, the parameters and variables of each code entry, in
    /// DWARF's order: a side table, so that a map without variables doesn't
    /// make each entry bigger.
    variables: Vec<Vec<Variable>>,
    /// With variables, the units that references from one unit into
    /// another lead to.
    units: Units,
    /// With variables, the type of each `DW_AT_type` of a variable that was
    /// read, which many share, also across units.
    types: HashMap<gimli::DebugInfoOffset, Option<Rc<Type>>>,
}

impl<'a> SourceMap<'a> {
    /// With `naming`, the map has the Scopes of functions and inlined calls,
    /// named by it, and with `emitted` also their variables.
    pub(crate) fn new(
        code_start: u64,
        naming: Option<&'a dyn FunctionNames>,
        emitted: Option<&'a Emitted<'a>>,
    ) -> Self {
        SourceMap {
            code_start,
            naming,
            emitted,
            sources: Vec::new(),
            source_indices: HashMap::new(),
            rows: Vec::new(),
            functions: HashMap::new(),
            code: Vec::new(),
            variables: Vec::new(),
            units: Units::default(),
            types: HashMap::new(),
        }
    }

    /// Adds the lines of one input unit, whose `files` they name, and with
    /// Scopes the functions and inlined calls of its entries, whose code
    /// `code` maps.
    pub(crate) fn add_unit(
        &mut self,
        unit: read::UnitRef<R>,
        files: &Files,
        lines: Vec<Line>,
        code: &CodeMap,
    ) {
        // The source index of each of the unit's files.
        let mut sources = HashMap::new();
        self.rows.reserve(lines.len());
        for (address, line) in lines {
            // Line 0 is code that no single source line produced, so it gets
            // no location rather than the location of the row before it.
            let location = line
                .filter(|&(_, line, _)| line != 0)
                .map(|(file, line, column)| {
                    let source = *sources
                        .entry(file)
                        .or_insert_with(|| self.source(files, file));
                    (source, line, column)
                });
            self.rows.push((self.code_start + address, location));
        }
        let Some(naming) = self.naming else {
            return;
        };
        // Without the prologue ends, which a line table that can't be read
        // doesn't give, no variable is bound.
        let prologue_ends = match self.emitted {
            Some(_) => prologue_ends(unit).unwrap_or_default(),
            None => Vec::new(),
        };
        let rust = self.emitted.is_some() && units::rust(unit);
        let mut walk = Walk {
            unit: Unit::walked(unit, rust),
            files,
            sources: &mut sources,
            code,
            naming,
            namespaces: Vec::new(),
            code_start: self.code_start,
            emitted: self.emitted,
            prologue_ends,
            frame_base: None,
        };
        unit.entries_tree(None)
            .and_then(|mut tree| walk.entry(self, tree.root()?, None))
            .expect("cannot read the DWARF entries");
    }

    /// The source index of a unit's file.
    fn source(&mut self, files: &Files, file: FileId) -> usize {
        self.intern(path(files, file))
    }

    /// The source index of a path.
    fn intern(&mut self, path: String) -> usize {
        let next = self.sources.len();
        *self.source_indices.entry(path).or_insert_with_key(|path| {
            self.sources.push(path.clone());
            next
        })
    }

    /// Whether the map's Scopes have variables.
    pub(crate) fn has_variables(&self) -> bool {
        self.emitted.is_some()
    }

    /// The parameters and variables of code entry `n`, with variables.
    pub(crate) fn variables(&self, n: usize) -> &[Variable] {
        self.variables.get(n).map_or(&[], |v| &v[..])
    }

    /// Returns the JSON source map.
    pub(crate) fn finish(mut self) -> String {
        // Readers take the last mapping at an offset, so where some lines end
        // and others start, the location goes last.
        self.rows
            .sort_by_key(|&(offset, location)| (offset, location.is_some()));
        let scopes = self.naming.map(|naming| scopes::build(&self, naming));

        // Keep only the sources that a mapping, a scope or a call site names,
        // rather than every file the line tables and entries list.
        let mut used = vec![false; self.sources.len()];
        for (_, location) in &self.rows {
            if let Some((source, ..)) = location {
                used[*source] = true;
            }
        }
        if let Some(scopes) = &scopes {
            scopes.mark_sources(&mut used);
        }
        let mut new_index = vec![usize::MAX; used.len()];
        let mut sources = Vec::new();
        for (i, path) in self.sources.iter().enumerate() {
            if used[i] {
                new_index[i] = sources.len();
                sources.push(path);
            }
        }

        let mut names = Names::default();
        let encoded = scopes.map(|scopes| scopes.encode(&new_index, sources.len(), &mut names));

        let mut json = String::from("{\"version\":3,\"sources\":[");
        push_list(&mut json, sources.into_iter().map(Some));
        json.push_str("],\"names\":[");
        push_list(&mut json, names.list.iter().map(Some));
        json.push_str("],\"mappings\":\"");
        json.push_str(&mappings(&self.rows, &new_index));
        json.push('"');
        if let Some((encoded_scopes, encoded_ranges)) = encoded {
            json.push_str(",\"scopes\":[");
            push_list(&mut json, encoded_scopes.iter().map(Option::as_ref));
            json.push_str("],\"ranges\":[");
            push_list(&mut json, encoded_ranges.iter().map(Some));
            json.push(']');
        }
        json.push('}');
        json
    }
}

/// The path of a unit's file: its name, under its directory and then the
/// unit's compilation directory, unless one of them is absolute.
fn path(files: &Files, file: FileId) -> String {
    let (comp_dir, dir, name) = files.path(file);
    let mut path = String::from_utf8_lossy(comp_dir).into_owned();
    if let Some(dir) = dir {
        push_path(&mut path, &String::from_utf8_lossy(dir));
    }
    push_path(&mut path, &String::from_utf8_lossy(name));
    normalize(&path)
}

fn push_path(path: &mut String, part: &str) {
    let absolute = part.starts_with(['/', '\\']) || part.as_bytes().get(1) == Some(&b':');
    if absolute || path.is_empty() {
        *path = part.to_owned();
    } else if !part.is_empty() {
        if !path.ends_with(['/', '\\']) {
            path.push('/');
        }
        path.push_str(part);
    }
}

/// Turns Windows separators (`\\`) into `/`, as source map URLs use, and
/// removes `.` and `..` segments, as browsers do for those URLs, so that one
/// file reached through different directories is one source.
fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    // The root: empty for `/a`, or a drive for `C:/a`.
    let root = |s: &str| s.is_empty() || (s.len() == 2 && s.ends_with(':'));
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            // `/..` is `/`, and `C:/..` is `C:/`.
            ".." if out.len() == 1 && root(out[0]) => {}
            ".." if out.last().is_some_and(|s| !s.is_empty() && *s != "..") => {
                out.pop();
            }
            segment => out.push(segment),
        }
    }
    out.join("/")
}

/// Walks the debugging information entries of one input unit.
struct Walk<'a> {
    unit: Unit<'a>,
    files: &'a Files<'a>,
    /// The source index of each of the unit's files.
    sources: &'a mut HashMap<FileId, usize>,
    code: &'a CodeMap<'a>,
    naming: &'a dyn FunctionNames,
    namespaces: Vec<String>,
    code_start: u64,
    /// The emitted locals and globals, if the Scopes have variables.
    emitted: Option<&'a Emitted<'a>>,
    /// The input addresses of the line table rows that end a prologue,
    /// sorted.
    prologue_ends: Vec<u64>,
    /// The `DW_AT_frame_base` of the subprogram the walk is in.
    frame_base: Option<read::Expression<R>>,
}

/// The code of an entry.
enum Code {
    /// It has no code attributes.
    None,
    /// All of its code was removed.
    Removed,
    /// With variables, its input ranges, and the sorted, disjoint module
    /// offset ranges of their emitted code.
    Ranges(Vec<(u64, u64)>, Vec<(u64, u64)>),
}

impl Walk<'_> {
    fn entry(
        &mut self,
        info: &mut SourceMap,
        node: gimli::EntriesTreeNode<R>,
        parent: Option<usize>,
    ) -> gimli::Result<()> {
        let entry = node.entry();
        let mut child_parent = parent;
        // With variables, the code entry that the variables among the
        // children belong to. Without, they aren't read, so that the map is
        // the same as without variable support.
        let mut own = None;
        let namespaces = self.namespaces.len();
        // With variables, the frame base to restore after an entry that
        // changes it.
        let mut frame_base = None;
        match entry.tag() {
            gimli::DW_TAG_namespace => {
                let name = match entry.attr_value(gimli::DW_AT_name) {
                    Some(name) => self.unit.string(name)?,
                    None => String::new(),
                };
                self.namespaces.push(name);
            }
            tag @ (gimli::DW_TAG_subprogram | gimli::DW_TAG_inlined_subroutine) => {
                let subprogram = tag == gimli::DW_TAG_subprogram;
                let offset = entry
                    .offset()
                    .to_debug_info_offset(&self.unit.header)
                    .unwrap()
                    .0;
                let mut function = FunctionEntry::default();
                let mut decl_file = None;
                let (mut call_file, mut call_line, mut call_column) = (None, 0, 0);
                // With variables: a subprogram has its own frame base, if
                // any, and an inlined call has its caller's unless it says
                // otherwise.
                if self.emitted.is_some() {
                    frame_base = Some(self.frame_base.clone());
                    if subprogram {
                        self.frame_base = None;
                    }
                }
                for attr in entry.attrs() {
                    match attr.name() {
                        gimli::DW_AT_name => function.name = Some(self.unit.string(attr.value())?),
                        gimli::DW_AT_linkage_name | gimli::DW_AT_MIPS_linkage_name => {
                            function.linkage_name = Some(self.unit.string(attr.value())?)
                        }
                        gimli::DW_AT_decl_file => decl_file = attr.udata_value(),
                        gimli::DW_AT_decl_line => function.decl_line = attr.udata_value(),
                        gimli::DW_AT_abstract_origin | gimli::DW_AT_specification => {
                            function.origin = self.reference(attr.value())
                        }
                        gimli::DW_AT_call_file => call_file = attr.udata_value(),
                        gimli::DW_AT_call_line => call_line = attr.udata_value().unwrap_or(0),
                        gimli::DW_AT_call_column => call_column = attr.udata_value().unwrap_or(0),
                        // One that isn't an expression, such as a location
                        // list, isn't read, rather than leaving the enclosing
                        // function's.
                        gimli::DW_AT_frame_base if self.emitted.is_some() => {
                            self.frame_base = match attr.value() {
                                AttributeValue::Exprloc(e) => Some(e),
                                _ => None,
                            };
                        }
                        _ => {}
                    }
                }
                if let Some(file) = decl_file {
                    function.decl_file = self.file(info, file);
                }
                let call = match call_file {
                    Some(file) if !subprogram => self
                        .file(info, file)
                        .map(|file| (file, call_line, call_column)),
                    _ => None,
                };
                if let Some(name) = &mut function.name {
                    if !self.namespaces.is_empty() {
                        *name = self.naming.qualify(&self.namespaces, name);
                    }
                }
                let origin = function.origin;
                if subprogram {
                    info.functions.insert(offset, function);
                }
                let function = if subprogram {
                    offset
                } else {
                    origin.unwrap_or(offset)
                };
                match self.code(entry)? {
                    // Removed code: skip the entry and everything inlined
                    // into it.
                    Code::Removed => {
                        self.leave(namespaces, frame_base);
                        return Ok(());
                    }
                    Code::None => {}
                    Code::Ranges(input, ranges) => {
                        let id = info.push(function, subprogram, false, call, ranges, parent);
                        child_parent = Some(id);
                        own = self.emitted.map(|_| (id, input));
                    }
                }
            }
            // A lexical block's variables are in scope in its code only. One
            // whose code can't be read is left out, with its variables.
            gimli::DW_TAG_lexical_block if self.emitted.is_some() => {
                if let Some(p) = parent {
                    match self.code(entry).unwrap_or(Code::None) {
                        Code::Removed => {
                            self.leave(namespaces, frame_base);
                            return Ok(());
                        }
                        Code::None => {}
                        Code::Ranges(input, ranges) => {
                            let function = info.code[p].function;
                            let id = info.push(function, false, true, None, ranges, parent);
                            child_parent = Some(id);
                            own = self.emitted.map(|_| (id, input));
                        }
                    }
                }
            }
            _ => {}
        }
        let mut children = node.children();
        while let Some(child) = children.next()? {
            if let Some((id, input)) = &own {
                let tag = child.entry().tag();
                if matches!(tag, gimli::DW_TAG_formal_parameter | gimli::DW_TAG_variable) {
                    if let Some(variable) = self.variable(info, child.entry(), input) {
                        info.variables[*id].push(variable);
                    }
                    continue;
                }
            }
            self.entry(info, child, child_parent)?;
        }
        self.leave(namespaces, frame_base);
        Ok(())
    }

    /// Restores the state of the walk from before an entry.
    fn leave(&mut self, namespaces: usize, frame_base: Option<Option<read::Expression<R>>>) {
        self.namespaces.truncate(namespaces);
        if let Some(frame_base) = frame_base {
            self.frame_base = frame_base;
        }
    }

    /// The emitted code of the entry's input ranges, as the rewritten DWARF
    /// has it.
    fn code(&self, entry: &read::DebuggingInformationEntry<R>) -> gimli::Result<Code> {
        let mut input = Vec::new();
        let mut ranges = Vec::new();
        let mut any_range = entry.attr(gimli::DW_AT_ranges).is_some();
        let mut iter = self.unit.die_ranges(entry)?;
        while let Some(range) = iter.next()? {
            any_range = true;
            // Only variables need the input ranges.
            if self.emitted.is_some() {
                input.push((range.begin, range.end));
            }
            for (_, begin, end) in self.code.ranges(range.begin, range.end) {
                ranges.push((self.code_start + begin, self.code_start + end));
            }
        }
        if !any_range {
            return Ok(Code::None);
        }
        if ranges.is_empty() {
            return Ok(Code::Removed);
        }
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.0 <= last.1 => last.1 = last.1.max(range.1),
                _ => merged.push(range),
            }
        }
        Ok(Code::Ranges(input, merged))
    }

    /// A parameter or variable of the entry whose input ranges are `scope`,
    /// if it has a name that can be read. Where the rest of its DWARF can't
    /// be read, it is unavailable.
    ///
    /// Out of line, so that [`Walk::entry`], which recurses through every
    /// entry, keeps a small stack frame.
    #[inline(never)]
    fn variable(
        &mut self,
        info: &mut SourceMap,
        entry: &read::DebuggingInformationEntry<R>,
        scope: &[(u64, u64)],
    ) -> Option<Variable> {
        let location = entry.attr_value(gimli::DW_AT_location);
        // The name, declaration and type can be on the abstract origin, as
        // for an inlined function's parameters, which can be in another
        // unit. Each is read with the unit of the entry it is on.
        let (mut name, mut decl_file, mut decl_line, mut ty) = (None, None, None, None);
        let (mut unit, mut entry) = (self.unit, entry.clone());
        for _ in 0..4 {
            let mut origin = None;
            for attr in entry.attrs() {
                match attr.name() {
                    gimli::DW_AT_name if name.is_none() => {
                        name = Some(unit.string(attr.value()).ok()?)
                    }
                    gimli::DW_AT_decl_file if decl_file.is_none() => {
                        decl_file = attr.udata_value().map(|file| (unit, file))
                    }
                    gimli::DW_AT_decl_line if decl_line.is_none() => decl_line = attr.udata_value(),
                    gimli::DW_AT_type if ty.is_none() => {
                        ty = info.units.reference(unit, attr.value())
                    }
                    gimli::DW_AT_abstract_origin => origin = Some(attr.value()),
                    _ => {}
                }
            }
            let Some(origin) = origin else {
                break;
            };
            let origin = info.units.reference(unit, origin);
            match origin.and_then(|(unit, offset)| Some((unit, unit.entry(offset).ok()?))) {
                Some(origin) => (unit, entry) = origin,
                // Without what its origin says, its type isn't known.
                None => {
                    ty = None;
                    break;
                }
            }
        }
        let name = name?;
        let ty = ty.and_then(|(unit, offset)| offset.to_debug_info_offset(&unit.header));
        let decl_file = match decl_file {
            Some((unit, file)) if unit.header.offset() != self.unit.header.offset() => {
                let files = info.units.files(unit);
                let path = files.and_then(|files| Some(path(&files, files.input_file(file)?)));
                path.map(|path| info.intern(path))
            }
            Some((_, file)) => self.file(info, file),
            None => None,
        };
        let decl = (decl_file, decl_line);
        let ty = match (ty, &location) {
            (Some(offset), Some(_)) => self.ty(info, offset),
            _ => None,
        };
        let mut bindings = Vec::new();
        if let (Some(emitted), Some(ty)) = (self.emitted, ty) {
            let read = match location {
                Some(AttributeValue::Exprloc(expression)) => {
                    for &(begin, end) in scope {
                        self.bind(emitted, begin, end, &expression, &ty, &mut bindings);
                    }
                    Ok(())
                }
                Some(AttributeValue::LocationListsRef(offset)) => {
                    self.bind_list(emitted, offset, &ty, &mut bindings)
                }
                Some(AttributeValue::DebugLocListsIndex(index)) => self
                    .unit
                    .locations_offset(index)
                    .and_then(|offset| self.bind_list(emitted, offset, &ty, &mut bindings)),
                _ => Ok(()),
            };
            // A location list that can't be read is unavailable throughout.
            if read.is_err() {
                bindings.clear();
            }
        }
        Some(Variable {
            name,
            decl,
            bindings: disjoint(bindings),
        })
    }

    fn bind_list(
        &self,
        emitted: &Emitted,
        offset: gimli::LocationListsOffset,
        ty: &Type,
        bindings: &mut Vec<(u64, u64, Rc<str>)>,
    ) -> gimli::Result<()> {
        let mut list = self.unit.locations(offset)?;
        while let Some(entry) = list.next()? {
            // `DW_LLE_default_location` covers what no other entry does,
            // which is left unavailable.
            if entry.range.begin == 0 && entry.range.end == u64::MAX {
                continue;
            }
            let (begin, end) = (entry.range.begin, entry.range.end);
            self.bind(emitted, begin, end, &entry.data, ty, bindings);
        }
        Ok(())
    }

    /// Adds the bindings of the emitted code of input `begin..end`, where
    /// the variable's location is `expression`.
    fn bind(
        &self,
        emitted: &Emitted,
        begin: u64,
        end: u64,
        expression: &read::Expression<R>,
        ty: &Type,
        bindings: &mut Vec<(u64, u64, Rc<str>)>,
    ) {
        let Some(f) = self.code.input_function(begin) else {
            return;
        };
        // Before its prologue ends, a function's frame base and the
        // parameters it spills are being set up, so nothing is bound there,
        // nor in a function without a prologue end.
        let i = self.prologue_ends.partition_point(|&a| a < f.start);
        let Some(&prologue_end) = self.prologue_ends.get(i).filter(|&&a| a < f.end) else {
            return;
        };
        let (input, begin, end) = (f.id, begin.max(prologue_end), end.min(f.end));
        let encoding = self.unit.encoding();
        let mut expressions: HashMap<usize, Option<Rc<str>>> = HashMap::new();
        for (o, start, run_end) in self.code.ranges(begin, end) {
            let expression = expressions.entry(o).or_insert_with(|| {
                let output = self.code.output_function(o);
                let local = |index| (emitted.local)(input, output, index);
                let indices = bindings::Indices {
                    local: &local,
                    global: emitted.global,
                    leaf: (emitted.leaf)(output),
                };
                let frame_base = self
                    .frame_base
                    .as_ref()
                    .and_then(|e| bindings::frame_base(e, encoding, &indices));
                let place = bindings::place(expression, encoding, frame_base.as_deref(), &indices)?;
                Some(bindings::expression(&place, ty)?.into())
            });
            if let Some(expression) = expression {
                let range = (self.code_start + start, self.code_start + run_end);
                bindings.push((range.0, range.1, expression.clone()));
            }
        }
    }

    /// The type of a variable, which many share.
    fn ty(&self, info: &mut SourceMap, offset: gimli::DebugInfoOffset) -> Option<Rc<Type>> {
        if let Some(ty) = info.types.get(&offset) {
            return ty.clone();
        }
        let ty = info.units.find(self.unit, offset);
        let ty = ty.and_then(|(unit, at)| bindings::ty(&info.units, unit, at));
        let ty = ty.map(Rc::new);
        info.types.insert(offset, ty.clone());
        ty
    }

    /// The `.debug_info` offset of a reference.
    fn reference(&self, value: AttributeValue<R>) -> Option<usize> {
        match value {
            AttributeValue::UnitRef(o) => o.to_debug_info_offset(&self.unit.header).map(|o| o.0),
            AttributeValue::DebugInfoRef(o) => Some(o.0),
            _ => None,
        }
    }

    /// The source index of an input file index.
    fn file(&mut self, info: &mut SourceMap, index: u64) -> Option<usize> {
        let file = self.files.input_file(index)?;
        let source = match self.sources.get(&file) {
            Some(&source) => source,
            None => {
                let source = info.source(self.files, file);
                self.sources.insert(file, source);
                source
            }
        };
        Some(source)
    }
}

impl SourceMap<'_> {
    /// Adds a code entry, and returns its index.
    fn push(
        &mut self,
        function: usize,
        subprogram: bool,
        block: bool,
        call: Option<Location>,
        ranges: Vec<(u64, u64)>,
        parent: Option<usize>,
    ) -> usize {
        let id = self.code.len();
        self.code.push(CodeEntry {
            function,
            subprogram,
            block,
            ranges,
            call,
            parent,
            children: Vec::new(),
            depth: parent.map_or(0, |p| self.code[p].depth + 1),
        });
        if let Some(p) = parent {
            self.code[p].children.push(id);
        }
        if self.emitted.is_some() {
            self.variables.push(Vec::new());
        }
        id
    }
}

/// The input addresses of a unit's line table rows that end a prologue,
/// sorted, leaving out sequences in code the linker discarded.
fn prologue_ends(unit: read::UnitRef<R>) -> gimli::Result<Vec<u64>> {
    let mut out = Vec::new();
    let Some(program) = unit.line_program.clone() else {
        return Ok(out);
    };
    let mut rows = program.rows();
    let mut start = None;
    while let Some((_, row)) = rows.next_row()? {
        let first = *start.get_or_insert(row.address());
        if row.prologue_end() && !dwarf::is_tombstone(first) {
            out.push(row.address());
        }
        if row.end_sequence() {
            start = None;
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// Sorted, disjoint bindings: where bindings with different expressions
/// overlap, neither is kept, and adjacent ones with the same expression are
/// merged.
fn disjoint(bindings: Vec<(u64, u64, Rc<str>)>) -> Vec<(u64, u64, Rc<str>)> {
    // Each binding's start and end, swept in order with the expressions of
    // the bindings that cover the code from there to the next point.
    let mut points: Vec<(u64, bool, &Rc<str>)> = bindings
        .iter()
        .filter(|b| b.0 < b.1)
        .flat_map(|b| [(b.0, true, &b.2), (b.1, false, &b.2)])
        .collect();
    points.sort_unstable_by_key(|&(at, start, _)| (at, start));
    let mut covering: HashMap<&Rc<str>, usize> = HashMap::new();
    let mut out: Vec<(u64, u64, Rc<str>)> = Vec::new();
    for (i, &(at, start, expression)) in points.iter().enumerate() {
        let count = covering.entry(expression).or_default();
        if start {
            *count += 1;
        } else {
            *count -= 1;
            if *count == 0 {
                covering.remove(expression);
            }
        }
        let next = match points.get(i + 1) {
            Some(&(next, ..)) if next > at => next,
            _ => continue,
        };
        let mut expressions = covering.keys();
        let (Some(&only), None) = (expressions.next(), expressions.next()) else {
            continue;
        };
        match out.last_mut() {
            Some(last) if last.1 == at && last.2 == *only => last.1 = next,
            _ => out.push((at, next, only.clone())),
        }
    }
    out
}

/// Encodes sorted `rows`, each the location from its offset on, as the
/// mappings of a source map. A mapping without a location ends the one before
/// it.
fn mappings(rows: &[(u64, Option<Location>)], new_index: &[usize]) -> String {
    let mut out = String::new();
    let mut written: Option<Option<Location>> = None;
    let (mut offset, mut source, mut line, mut column) = (0, 0, 0, 0);
    for (i, &(at, location)) in rows.iter().enumerate() {
        let replaced = rows.get(i + 1).is_some_and(|next| next.0 == at);
        let unchanged = written.unwrap_or(None) == location;
        if replaced || unchanged {
            continue;
        }
        if written.is_some() {
            out.push(',');
        }
        vlq(&mut out, at as i64 - offset);
        offset = at as i64;
        if let Some((s, l, c)) = location {
            let (s, (l, c)) = (new_index[s], scopes::position(l, c));
            vlq(&mut out, s as i64 - source);
            vlq(&mut out, l as i64 - line);
            vlq(&mut out, c as i64 - column);
            (source, line, column) = (s as i64, l as i64, c as i64);
        }
        written = Some(location);
    }
    out
}

/// Appends `value` as a base64 VLQ, the encoding of source map fields.
pub(crate) fn vlq(out: &mut String, value: i64) {
    vlq_unsigned(out, (value.unsigned_abs() << 1) | u64::from(value < 0));
}

/// Appends `value` as a base64 VLQ without a sign bit, as the Scopes items'
/// unsigned values are.
pub(crate) fn vlq_unsigned(out: &mut String, mut rest: u64) {
    const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    loop {
        let digit = (rest & 31) as usize;
        rest >>= 5;
        out.push(BASE64[digit | if rest > 0 { 32 } else { 0 }] as char);
        if rest == 0 {
            return;
        }
    }
}

/// The `names` of the source map.
#[derive(Default)]
pub(crate) struct Names {
    list: Vec<String>,
    indices: HashMap<String, usize>,
}

impl Names {
    pub(crate) fn index(&mut self, name: &str) -> usize {
        if let Some(&i) = self.indices.get(name) {
            return i;
        }
        self.list.push(name.to_owned());
        self.indices.insert(name.to_owned(), self.list.len() - 1);
        self.list.len() - 1
    }
}

/// Appends JSON strings, or `null`s, separated by commas.
fn push_list<'a>(out: &mut String, items: impl Iterator<Item = Option<&'a String>>) {
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        let Some(item) = item else {
            out.push_str("null");
            continue;
        };
        out.push('"');
        for c in item.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vlq_matches_the_spec_examples() {
        let encode = |value| {
            let mut out = String::new();
            vlq(&mut out, value);
            out
        };
        assert_eq!(encode(0), "A");
        assert_eq!(encode(1), "C");
        assert_eq!(encode(-1), "D");
        assert_eq!(encode(15), "e");
        assert_eq!(encode(16), "gB");
        assert_eq!(encode(-16), "hB");
        assert_eq!(encode(1000), "w+B");
    }

    #[test]
    fn paths_are_normalized() {
        assert_eq!(
            normalize("/rustc/x/library/core/src/../../stdarch/src/mod.rs"),
            "/rustc/x/library/stdarch/src/mod.rs"
        );
        assert_eq!(normalize("/a/./b/../../../c"), "/c");
        assert_eq!(normalize("../a/./b/../c"), "../a/c");
    }

    #[test]
    fn windows_paths_use_slashes_and_are_normalized() {
        assert_eq!(normalize("C:\\a\\..\\b\\.\\c.rs"), "C:/b/c.rs");
        assert_eq!(normalize("C:\\..\\a.rs"), "C:/a.rs");
        assert_eq!(normalize("C:\\proj/src\\lib.rs"), "C:/proj/src/lib.rs");
        assert_eq!(normalize("..\\a\\b.rs"), "../a/b.rs");
        // A unit's directory and file joined into one path.
        let mut path = "C:\\Users\\me\\proj".to_owned();
        push_path(&mut path, "src\\..\\src");
        push_path(&mut path, "lib.rs");
        assert_eq!(normalize(&path), "C:/Users/me/proj/src/lib.rs");
        let mut path = "C:\\proj".to_owned();
        push_path(&mut path, "D:\\deps\\x.rs");
        assert_eq!(normalize(&path), "D:/deps/x.rs");
    }

    #[test]
    fn mappings_end_at_code_without_a_location() {
        let rows = vec![
            (10, None),
            (12, Some((0, 5, 9))),
            (14, Some((0, 5, 9))),
            (16, None),
            (17, None),
            (20, Some((1, 3, 0))),
            (30, None),
            // A sequence that starts where another one ends.
            (30, Some((1, 6, 1))),
        ];
        // The leading row without a location and repeated locations are
        // dropped, and the location at 30 wins over the end before it.
        assert_eq!(mappings(&rows, &[0, 1]), "YAIQ,I,ICFR,UAGA");
    }

    #[test]
    fn overlapping_bindings_are_dropped() {
        let b = |begin, end, e: &str| (begin, end, Rc::from(e));
        let bindings = vec![
            b(10, 20, "a"),
            // The same expression, overlapping and adjacent: merged.
            b(15, 25, "a"),
            b(25, 30, "a"),
            // A different one over part of it: neither is kept there.
            b(18, 22, "b"),
            // Empty, and on its own.
            b(40, 40, "c"),
            b(50, 60, "c"),
        ];
        let expected = vec![b(10, 18, "a"), b(22, 30, "a"), b(50, 60, "c")];
        assert_eq!(disjoint(bindings), expected);
    }

    /// `disjoint` gives what checking each piece between the bindings'
    /// starts and ends against every binding does.
    #[test]
    fn disjoint_bindings_match_a_check_of_every_piece() {
        fn naive(bindings: &[(u64, u64, Rc<str>)]) -> Vec<(u64, u64, Rc<str>)> {
            let mut points: Vec<u64> = bindings.iter().flat_map(|b| [b.0, b.1]).collect();
            points.sort_unstable();
            points.dedup();
            let mut out: Vec<(u64, u64, Rc<str>)> = Vec::new();
            for w in points.windows(2) {
                let mut covering = bindings.iter().filter(|b| b.0 <= w[0] && w[1] <= b.1);
                let Some(first) = covering.next() else {
                    continue;
                };
                if covering.any(|b| b.2 != first.2) {
                    continue;
                }
                match out.last_mut() {
                    Some(last) if last.1 == w[0] && last.2 == first.2 => last.1 = w[1],
                    _ => out.push((w[0], w[1], first.2.clone())),
                }
            }
            out
        }
        let mut seed = 1u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..500 {
            let bindings: Vec<_> = (0..next(8))
                .map(|_| {
                    let begin = next(30);
                    let e: Rc<str> = ["a", "b", "c"][next(3) as usize].into();
                    (begin, begin + next(10), e)
                })
                .collect();
            assert_eq!(disjoint(bindings.clone()), naive(&bindings), "{bindings:?}");
        }
    }
}
