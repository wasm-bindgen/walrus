# `walrus` Change Log

--------------------------------------------------------------------------------

## Unreleased

Released YYYY-MM-DD.

### Added

* TODO (or remove section if none)

### Changed

* TODO (or remove section if none)

### Deprecated

* TODO (or remove section if none)

### Removed

* TODO (or remove section if none)

### Fixed

* A `DW_AT_high_pc` size in code the linker already removed keeps its
  fixed-width form instead of becoming `DW_FORM_udata`, which made Binaryen
  abort with "compile unit size was incorrect" when updating the DWARF.
* With `generate_dwarf`, the local indices in the expressions of a DIE that
  gives its code as `DW_AT_ranges`, rather than `DW_AT_low_pc`, are
  remapped with the indices of the function that code is in. They were
  remapped with its parent's function, usually dropping the location or
  naming the wrong local. Code in several functions that number a local
  differently gets a location list with the right local in each, and each
  part of a location list entry spanning functions uses its own function's
  indices. A `DW_LLE_default_location` can't be split, so it's dropped if
  its locals differ between those functions.
* DWARF that can't be read is dropped with a warning instead of making
  `emit_wasm` panic, whether converted for `generate_dwarf` or read for a
  source map. That includes a DWARF 4 `DW_LNE_define_file` with an empty
  name, or a `DW_LNS_advance_line` of `i64::MIN`, which make gimli panic.
* With `generate_dwarf`, line programs are written with one byte per
  instruction and one operation each, as Wasm has, whatever the input's
  header said. A header with a minimum instruction length above 1, or a
  line base and range that can't encode an advance, made `emit_wasm` panic.
* With `generate_dwarf`, an entry with a `DW_AT_high_pc` whose
  `DW_AT_low_pc` isn't an address, or is the tombstone of discarded code with
  a `DW_AT_high_pc` that's neither a size nor a tombstone, is written as
  removed code. Its attributes were
  copied unchanged or mapped one at a time, so a discarded function could
  get a range over live code.

### Security

* TODO (or remove section if none)

## 0.29.0

Released 2026-11-24.

### Added

* `ModuleConfig::function_order` takes a closure that decides the order
  defined functions are emitted, and so numbered, in. It is given every
  defined function as a `FunctionInfo`, with its size and how many times its
  index is written, in the default order (largest first) to reorder. For
  example, sorting by `Reverse(f.uses())` gives the shortest LEB128 indices to
  the most-referenced functions, which makes most modules smaller. The default
  order isn't guaranteed and may change; give a closure to depend on one.
* `ModuleConfig::generate_source_map` and `Module::emit_wasm_with_source_map`
  build a source map of the emitted module from its DWARF, with the
  [Scopes](https://tc39.es/ecma426/branch/proposal-scopes/) of its functions
  and inlined calls, and point the module at it with a `sourceMappingURL`
  section. Each source file gets a `Module` scope around the `Function`
  scopes of its functions, which the generic copies and shims of a function
  share.
  `ModuleConfig::source_map_scopes(false)` leaves the Scopes out, for a map
  with only mappings.

### Changed

* An `if` whose `else` arm is empty is emitted without the `else`, saving a
  byte per `if`. This was a TODO in the emitter; parsing already turned a
  missing `else` into an empty one.
* gimli is updated from 0.32 to 0.34. `ModuleDebugData::dwarf` is a gimli
  type, so code that reads it needs gimli 0.34 too.
* The minimum supported Rust version is now 1.88, which gimli 0.34 requires,
  and `Cargo.toml` declares it. gimli's `Dwarf::convert` API first shipped in
  0.33, which also requires 1.88.
* `ModuleDebugData` has a private field, so it can no longer be built with a
  struct expression; use `Default`.
* With `generate_dwarf`, `DW_AT_macros`, `DW_AT_macro_info` and
  `DW_AT_GNU_macros` are removed. walrus never emitted the macro sections
  they point into, because gimli can't write them.
* With the `parallel` feature, parsing finds the block types of legacy `catch`
  handlers in parallel. This scan decodes every function body. It runs for
  any module with a tag that has params, such as an Emscripten module built
  with C++ exceptions, or with a function type that has two or more results.

### Fixed

* `VisitorMut`'s per-instruction methods (`visit_const_mut` and so on) no
  longer visit the instruction's fields by default. The traversal already
  does that, so a `VisitorMut` that only overrode, say, `visit_value_mut` saw
  every field twice. `Visitor` already behaved this way.
* `visit_instr_seq_id` is no longer called for the branch target of
  `br_on_null`, `br_on_non_null`, `br_on_cast` and `br_on_cast_fail`, matching
  `br`, `br_if` and `br_table`.
* `visit_instr_seq_id` is now called for legacy `try` `catch` and `catch_all`
  handler blocks, matching the `try` body.
* With `generate_dwarf`, location and range lists now follow the code walrus
  moved. Offsets from a base address (DWARF 4 `.debug_loc`/`.debug_ranges`
  entries and DWARF 5 `DW_LLE_offset_pair`/`DW_RLE_offset_pair`) were
  previously treated as addresses or copied unchanged, so almost every
  location list LLVM writes pointed at the wrong code. walrus now converts
  DWARF with gimli's `Dwarf::convert` API instead of `Dwarf::from`, which
  gimli documents as unsuitable for complex address transformations.
* `generate_dwarf` no longer panics on DWARF 5 line programs that use file
  index 0, as clang writes them.
* A line sequence that covers several functions is split per function, so
  its rows stay in address order after walrus reorders functions.
* With `generate_dwarf`, the local and global indices in
  `DW_OP_WASM_location` are remapped to the ones walrus emits. walrus groups
  locals by type and drops unused ones, so 10-24% of the local indices in
  optimized Rust builds named the wrong local. Locations of removed locals
  and globals are dropped.
* With `generate_dwarf`, `DW_OP_addr` keeps its address. In Wasm it's a
  linear memory address of static data, but walrus treated it as a code
  address, so the locations of static and global variables were replaced,
  usually with the removed-code tombstone.
* DWARF now follows code that passes insert, copy or remove, and locals they
  replace. Each line row, range, location list entry and code address is
  derived from where its input instructions were emitted, so code that is
  now in several places gets a `DW_AT_ranges` list, and a local a pass
  replaced is found through the instructions that used it. A variable whose
  code was copied into another function, which numbers its locals
  differently, gets a location list with the right local in each, and code
  copied from another compile unit keeps its line rows. Previously
  addresses were mapped through a table that kept one place per input
  instruction.
* Line rows stay on the instructions they describe. In a Rust -O0 build,
  133 instructions whose row was line 0 were given other lines. `delegate`
  also keeps its row now.

## 0.28.0

Released 2026-11-03.

### Changed

* `LocalFunction::original_range` and `CodeTransform::function_ranges` now
  start at the function body, after the body's size, rather than at the size.

* `CodeTransform::code_section_start` is now the start of the code section's
  contents, at the function count, for any number of functions. It was
  previously two bytes before the first function's size.

### Fixed

* DWARF code addresses are no longer one byte off in modules with fewer than
  128 or with 16,384 or more functions. The emitted DWARF assumed that the
  code section's function count takes two bytes.

* A function's DWARF start address no longer moves when walrus emits its
  body's size in a different number of bytes than the original module did,
  as when re-encoding shrinks or grows a body across 128 or 16,384 bytes.

* A function's DWARF start address is no longer moved into its local
  declarations when a transform adds locals to a function that had none.

## 0.27.3

Released 2026-10-24.

### Added

* `ModuleConfig::legacy_exceptions` turns off support for the legacy exception
  handling instructions (`try`, `catch`, `catch_all`, `delegate` and
  `rethrow`). It defaults to `true`, so parsing is unchanged unless it is set
  to `false`, in which case modules that use them fail validation.

### Changed

* Emitting a module walks each function body once, before emission, to find
  its size, the locals and data segments it uses, and its `ref.func` targets,
  instead of walking every body four times for these. Emission of large
  modules is roughly 40% faster.
* Parsing builds `LocalFunction::instruction_mapping` by pushing onto a `Vec`
  instead of inserting every operator offset into a `BTreeMap`. The table's
  contents are unchanged; parsing large modules is roughly a third faster.
* Parsing skips the serial pre-scan of every function body for legacy
  `catch` handler types when the module has no tag with params and no function
  type with more than one result, or when `ModuleConfig::legacy_exceptions` is
  `false`, since the pre-scan can't register a type then.
* Parsing builds each instruction sequence on a shared scratch stack and moves
  it into its `InstrSeq` at its exact size when the block ends, rather than
  growing every block's `Vec` one push at a time.
* With the `parallel` feature, function bodies are parsed and emitted one
  function per rayon task. Walrus emits functions largest first, so splitting
  the function list into contiguous chunks left one thread with most of the
  work, both when emitting and when parsing walrus-emitted modules.

### Fixed

* Parsing no longer panics with "No Try instruction found to add catch clause
  to" on a valid module that has a legacy `try` with a `catch`, `catch_all` or
  `delegate` in unreachable code.

## 0.27.2

### Fixed

* `DW_AT_high_pc` is now emitted as fixed-width `DW_FORM_data4` (as LLVM does)
  rather than `DW_FORM_udata`. Tools that patch code addresses in place, such
  as binaryen's DWARF update under `wasm-opt -g`, rely on the encoded size not
  changing and aborted with "compile unit size was incorrect" on walrus output.

## 0.27.1

### Fixed

* DWARF addresses in removed code are now tombstoned as `-2` instead of `-1`.
  In DWARF 4 `.debug_loc`/`.debug_ranges` with 4-byte addresses a `begin` of
  `-1` is the base address selection marker, so the previous tombstone made
  the rest of the section unparseable (`llvm-dwarfdump`: "unexpected end of
  data"; `wasm-opt -g`: "debug_loc error").

## 0.27.0

Released 2026-09-08.

### Removed

* `memory.discard` experimental instruction removed

### Changed

* Emit `dylink.0` and legacy `dylink` metadata before standard sections, preserving their payloads.

--------------------------------------------------------------------------------

## 0.15.0

Released 2020-02-03.

### Added

* Added support for typed `select` instructions.

--------------------------------------------------------------------------------

## 0.14.0

--------------------------------------------------------------------------------

## 0.13.0

--------------------------------------------------------------------------------

## 0.12.0

Released 2019-09-10.

### Added

* Added support for multi-value Wasm!

* Added `ModuleExports::get_exported_{func, table, memory, global}` helper
  functions to get an export by the id of the thing that it is exporting (if
  any).

* Added fuzz testing with libFuzzer and `cargo fuzz`.

### Changed

* No longer using the "derive" feature from `failure`, which should result in
  slimmer dependency graphs and faster builds.

* `Module::emit_wasm` is no longer fallible. It never actually did ever return
  an `Err` and now the type signature reflects that.

--------------------------------------------------------------------------------

## 0.11.0

Released 2019-08-13.

### Added

* `walrus::Module::write_graphviz_dot`: You can now render a whole Wasm module
  as a GraphViz Dot file (previously you could only do one function at a time)
  and it will also show the relationships between all the various Wasm
  structures (previously it only showed the relationships between instructions).

### Changed

* The intermediate representation for instructions (`walrus::ir::*`) has been
  overhauled. `Expr` has been renamed to `Instr`, and an operator no longer
  points to its operands as nested children in the AST. Instead of representing
  every instruction as a node in an AST, now there is a tree of instruction
  sequences. An instruction sequence is a vector of `Instr`s that relate to each
  other implicitly via their effect on the stack. A nested `block ... end`,
  `loop ... end`, or `if ... else ... end` form new nested instruction
  sequences.

* The `Visitor` and `VisitorMut` traits and traversing the IR has also been
  overhauled:

    * Visitors are no longer recursive, and should never recursively call
      `self.visit_foo()` from inside `self.visit_bar()`. Not in the default
      provided trait methods and not in any user-written overrides of those
      trait methods.

    * There are now *traversal functions* which take a visitor, a
      `LocalFunction`, and a start `InstrSeqId`, and then perform some kind of
      traversal over the function's IR from the given start sequence. These
      traversal functions are *not* recursive, and are implemented with explicit
      work lists and while loops. This avoids blowing the stack on deeply nested
      Wasm inputs. Although we can still OOM, we leave fixing that to future
      PRs. Right now there are only two traversals, because that is all we've
      needed so far: an in-order DFS for immutable visitors (needs to be
      in-order so we can encode instructions in the right order) and a pre-order
      DFS for mutable visitors (pre-order is the easiest traversal to implement
      iteratively). We can add more traversals as we need them.

### Removed

* The `Dot` trait has been made internal. Use the new
  `walrus::Module::write_graphviz_dot` method instead.

* The `Visit` trait is no longer exported in the public API, and has been made
  internal. Use the new traversal functions instead (`walrus::ir::dfs_in_order`
  and `walrus::ir::dfs_pre_order_mut`).

--------------------------------------------------------------------------------

## 0.10.0

--------------------------------------------------------------------------------

## 0.9.0

--------------------------------------------------------------------------------

## 0.8.0

Released 2019-06-05.

### Added

* Added `ModuleExports::iter_mut` for iterating over exclusive references to a
  module's exports.

* Added a `ModuleConfig::on_parse` hook, which has access to a map from indices
  in the original Wasm binary to the newly assigned walrus IDs. This is a good
  time to parse custom sections that reference functions or types or whatever by
  index.

* The `TableKind` enum now has various `unwrap_*` helpers to get a particular
  variant's inner data or else panic.

* Added `ModuleFunctions::by_name` to get a function ID by function name.

### Changed

* The `CustomSection::data` trait method now has a new parameter: a map from
  walrus IDs to their indices in the new wasm binary we are emitting. This is
  useful for custom sections that reference functions or types or whatever by
  index.

--------------------------------------------------------------------------------

## 0.7.0

Released 2019-05-17.

### Added

* Added the `walrus::ModuleCustomSections` API for working with arbitrary custom
  sections, including and especially custom sections that `walrus` itself has no
  special knowledge of. This is exposed as the `customs` field of a
  `walrus::Module`.

* Added the `Module::with_config` constructor method to create a default, empty
  module that uses the given configuration.

### Removed

* The `walrus::Module::custom` vector of raw custom modules has been removed and
  is superceded by the new `walrus::ModuleCustomSections` API. If you were using
  this and the old `CustomSection` type, switch to use the `RawCustomSection`
  type with `ModuleCustomSections`.

--------------------------------------------------------------------------------

## 0.6.0

Released 2019-05-02.

### Added

* `ModuleConfig::parse_file` and `Module::parse_file_with_config` helper
  functions to easily parse a Wasm file from disk with a given configuration.

### Changed

* `ModuleConfig::parse` takes `&self` instead of `&mut self` now. This was just
  an oversight / copy-past error before.

--------------------------------------------------------------------------------

## 0.5.0

--------------------------------------------------------------------------------

## 0.4.0

--------------------------------------------------------------------------------

## 0.3.0

Released 2019-02-19.

### Added

* Added support for the [reference
  types](https://github.com/WebAssembly/reference-types/blob/master/proposals/reference-types/Overview.md)
  wasm proposal. [#50](https://github.com/rustwasm/walrus/pull/50)
* Can finish a `FunctionBuilder` with the relevant `&mut` parts of a module,
  rather than a whole `&mut Module`. This is useful when some parts of the
  module are mutably borrowed
  elsewhere. [#56](https://github.com/rustwasm/walrus/pull/56)
* Can get a `FunctionBuilder` from an existing `LocalFunction` so you can build
  new expressions for the
  function. [#54](https://github.com/rustwasm/walrus/pull/54)
* Added the ability to delete functions, imports, exports, etc. Usually it is
  easier to just let the builtin GCing emit only the necessary bits of the wasm
  binary, but manually deleting will remove the item from iterators over the
  module's parts. If you delete a thing, you are responsible for ensuring that
  nothing else is referencing it (eg there are no remaining calls to a function
  that you are deleting, etc). [#58](https://github.com/rustwasm/walrus/pull/58)
* Added an `id` getter for
  `Import`s. [#59](https://github.com/rustwasm/walrus/pull/59)
* Added a mutable iterator for tables in a
  module. [#59](https://github.com/rustwasm/walrus/pull/59)
* Added a convenience function for getting the main function table for a
  module. [#57](https://github.com/rustwasm/walrus/pull/57)

### Changed

* The `WithSideEffects` expression variant can have arbitrary stack-neutral side
  effects before its value now, in addition to after its
  value. [#55](https://github.com/rustwasm/walrus/pull/55)

--------------------------------------------------------------------------------

## 0.2.1

Released 2019-02-14.

### Added

* Added configuration options for controlling emission of the producers section

--------------------------------------------------------------------------------

## 0.2.0

Released 2019-02-14.

### Added

* Added configuration options for controlling emission of the DWARF and name
  custom sections.

### Changed

* Changed the synthetic naming option from "generate_names" to
  "generate_synthetic_names_for_anonymous_items" to more accurately reflect what
  it does.

--------------------------------------------------------------------------------

## 0.1.0

Released 2019-02-12.

### Added

* Initial release!
