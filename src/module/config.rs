use crate::error::Result;
use crate::ir::InstrLocId;
use crate::module::{FunctionInfo, Module};
use crate::parse::IndicesToIds;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use wasmparser::WasmFeatures;

/// Type alias for the on_parse callback function.
type OnParseFn = Box<dyn Fn(&mut Module, &IndicesToIds) -> Result<()> + Sync + Send + 'static>;

/// Type alias for the on_instr_loc callback function.
type OnInstrLocFn = Box<dyn Fn(&usize) -> InstrLocId + Sync + Send + 'static>;

/// Type alias for the function_order callback function.
type FunctionOrderFn = Arc<dyn Fn(&Module, &mut [FunctionInfo]) + Sync + Send + 'static>;

/// Configuration for a `Module` which currently affects parsing.
#[derive(Default)]
pub struct ModuleConfig {
    pub(crate) generate_dwarf: bool,
    pub(crate) generate_source_map: bool,
    pub(crate) skip_source_map_scopes: bool,
    pub(crate) source_map_variables: bool,
    pub(crate) generate_synthetic_names_for_anonymous_items: bool,
    pub(crate) only_stable_features: bool,
    pub(crate) skip_strict_validate: bool,
    pub(crate) skip_producers_section: bool,
    pub(crate) skip_name_section: bool,
    pub(crate) skip_legacy_exceptions: bool,
    pub(crate) preserve_code_transform: bool,
    pub(crate) on_parse: Option<OnParseFn>,
    pub(crate) on_instr_loc: Option<OnInstrLocFn>,
    pub(crate) function_order: Option<FunctionOrderFn>,
}

impl Clone for ModuleConfig {
    fn clone(&self) -> ModuleConfig {
        ModuleConfig {
            // These are all cloned...
            generate_dwarf: self.generate_dwarf,
            generate_source_map: self.generate_source_map,
            skip_source_map_scopes: self.skip_source_map_scopes,
            source_map_variables: self.source_map_variables,
            generate_synthetic_names_for_anonymous_items: self
                .generate_synthetic_names_for_anonymous_items,
            only_stable_features: self.only_stable_features,
            skip_strict_validate: self.skip_strict_validate,
            skip_producers_section: self.skip_producers_section,
            skip_name_section: self.skip_name_section,
            skip_legacy_exceptions: self.skip_legacy_exceptions,
            preserve_code_transform: self.preserve_code_transform,
            function_order: self.function_order.clone(),

            // ... and these are left empty.
            on_parse: None,
            on_instr_loc: None,
        }
    }
}

impl fmt::Debug for ModuleConfig {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // Destructure `self` so that we get compilation errors if we forget to
        // add new fields to the debug here.
        let ModuleConfig {
            ref generate_dwarf,
            ref generate_source_map,
            ref skip_source_map_scopes,
            ref source_map_variables,
            ref generate_synthetic_names_for_anonymous_items,
            ref only_stable_features,
            ref skip_strict_validate,
            ref skip_producers_section,
            ref skip_name_section,
            ref skip_legacy_exceptions,
            ref preserve_code_transform,
            ref on_parse,
            ref on_instr_loc,
            ref function_order,
        } = self;

        f.debug_struct("ModuleConfig")
            .field("generate_dwarf", generate_dwarf)
            .field("generate_source_map", generate_source_map)
            .field("skip_source_map_scopes", skip_source_map_scopes)
            .field("source_map_variables", source_map_variables)
            .field(
                "generate_synthetic_names_for_anonymous_items",
                generate_synthetic_names_for_anonymous_items,
            )
            .field("only_stable_features", only_stable_features)
            .field("skip_strict_validate", skip_strict_validate)
            .field("skip_producers_section", skip_producers_section)
            .field("skip_name_section", skip_name_section)
            .field("skip_legacy_exceptions", skip_legacy_exceptions)
            .field("preserve_code_transform", preserve_code_transform)
            .field("on_parse", &on_parse.as_ref().map(|_| ".."))
            .field("on_instr_loc", &on_instr_loc.as_ref().map(|_| ".."))
            .field("function_order", &function_order.as_ref().map(|_| ".."))
            .finish()
    }
}

impl ModuleConfig {
    /// Creates a fresh new configuration with default settings.
    pub fn new() -> ModuleConfig {
        ModuleConfig::default()
    }

    /// Sets a flag to whether DWARF debug sections are generated for this
    /// module.
    ///
    /// By default this flag is `false`. Note that any emitted DWARF is
    /// currently wildly incorrect and buggy, and is also larger than the wasm
    /// itself!
    pub fn generate_dwarf(&mut self, generate: bool) -> &mut ModuleConfig {
        self.generate_dwarf = generate;
        // generate_dwarf implies preserve_code_transform
        self.preserve_code_transform = generate || self.preserve_code_transform;
        self
    }

    /// Sets a flag to whether [`Module::emit_wasm_with_source_map`] builds a
    /// source map of the emitted module from its DWARF, with the [Scopes]
    /// of inlined calls.
    ///
    /// The map's `sources` are the paths that DWARF records, joined to each
    /// unit's compilation directory, so they are usually absolute paths on
    /// the build machine. Callers that serve the map relocate them, for
    /// example relative to the map, or have rustc record other paths with
    /// `--remap-path-prefix`.
    ///
    /// The DWARF sections are only written to the module when
    /// [`ModuleConfig::generate_dwarf`] is also set. By default this flag is
    /// `false`.
    ///
    /// [Scopes]: https://tc39.es/ecma426/branch/proposal-scopes/
    pub fn generate_source_map(&mut self, generate: bool) -> &mut ModuleConfig {
        self.generate_source_map = generate;
        // generate_source_map implies preserve_code_transform
        self.preserve_code_transform = generate || self.preserve_code_transform;
        self
    }

    /// Sets a flag to whether the source map that
    /// [`ModuleConfig::generate_source_map`] enables has [Scopes]: the
    /// `scopes` and `ranges` that describe source functions and inlined
    /// calls, and the `names` they use.
    ///
    /// Without them, the map has only `mappings`, `sources` and `names`
    /// (empty), which is smaller and quicker to build, and readers that
    /// don't support Scopes show the same thing. By default this flag is
    /// `true`.
    ///
    /// [Scopes]: https://tc39.es/ecma426/branch/proposal-scopes/
    pub fn source_map_scopes(&mut self, scopes: bool) -> &mut ModuleConfig {
        self.skip_source_map_scopes = !scopes;
        self
    }

    /// Sets a flag to whether the [Scopes] of the source map that
    /// [`ModuleConfig::generate_source_map`] enables describe variables: the
    /// parameters and variables of each function, inlined call and lexical
    /// block in the DWARF, and for each piece of emitted code, the
    /// JavaScript expression that a debugger evaluates in the paused Wasm
    /// frame to read each variable's value. The expressions use V8's Wasm
    /// debug proxy (`locals`, `globals` and `memories`), so only Chrome
    /// DevTools reads them today.
    ///
    /// A variable whose location or type isn't translated exactly is listed
    /// as unavailable. This needs the DWARF of a build with full debugging
    /// information (`debug = 2` for Rust), and only has an effect with
    /// [`ModuleConfig::source_map_scopes`] on. By default this flag is
    /// `false`.
    ///
    /// [Scopes]: https://tc39.es/ecma426/branch/proposal-scopes/
    pub fn source_map_variables(&mut self, variables: bool) -> &mut ModuleConfig {
        self.source_map_variables = variables;
        self
    }

    /// Whether parsing records the input local indices of each function,
    /// which rewritten DWARF and variable bindings refer to.
    pub(crate) fn records_input_locals(&self) -> bool {
        self.generate_dwarf || self.variables_in_source_map()
    }

    /// Whether the source map describes variables.
    pub(crate) fn variables_in_source_map(&self) -> bool {
        self.generate_source_map && !self.skip_source_map_scopes && self.source_map_variables
    }

    /// Sets a flag to whether the custom "name" section is generated for this
    /// module.
    ///
    /// The "name" section contains symbol names for the module, functions,
    /// locals, types, memories, tables, data, elements and globals.
    /// When enabled, stack traces will use these names, instead of
    /// `wasm-function[123]`.
    ///
    /// By default this flag is `true`.
    pub fn generate_name_section(&mut self, generate: bool) -> &mut ModuleConfig {
        self.skip_name_section = !generate;
        self
    }

    /// Sets a flag to whether synthetic debugging names are generated for
    /// anonymous locals/functions/etc when parsing and running passes for this
    /// module.
    ///
    /// By default this flag is `false`, and it will generate quite a few names
    /// if enabled!
    pub fn generate_synthetic_names_for_anonymous_items(
        &mut self,
        generate: bool,
    ) -> &mut ModuleConfig {
        self.generate_synthetic_names_for_anonymous_items = generate;
        self
    }

    /// Indicates whether the module, after parsing, performs strict validation
    /// of the wasm module to adhere with the current version of the wasm
    /// specification.
    ///
    /// This can be expensive for some modules and strictly isn't required to
    /// create a `Module` from a wasm file. This includes checks such as "atomic
    /// instructions require a shared memory".
    ///
    /// By default this flag is `true`
    pub fn strict_validate(&mut self, strict: bool) -> &mut ModuleConfig {
        self.skip_strict_validate = !strict;
        self
    }

    /// Indicates whether the module will have the "producers" custom section
    /// which preserves the original producers and also includes `walrus`.
    ///
    /// This is generally used for telemetry in browsers, but for otherwise tiny
    /// wasm binaries can add some size to the binary.
    ///
    /// By default this flag is `true`
    pub fn generate_producers_section(&mut self, generate: bool) -> &mut ModuleConfig {
        self.skip_producers_section = !generate;
        self
    }

    /// Indicates whether this module is allowed to use only stable WebAssembly
    /// features or not.
    ///
    /// This is currently used to disable some validity checks required by the
    /// WebAssembly specification. It's not religiously adhered to throughout
    /// the codebase, even if set to `true` some unstable features may still be
    /// allowed.
    ///
    /// By default this flag is `false`.
    pub fn only_stable_features(&mut self, only: bool) -> &mut ModuleConfig {
        self.only_stable_features = only;
        self
    }

    /// Sets a flag to whether the legacy exception handling instructions
    /// (`try`, `catch`, `catch_all`, `delegate` and `rethrow`) are accepted
    /// when parsing.
    ///
    /// These come from the phase 1 exception handling proposal, which the
    /// standard `try_table` and `throw_ref` instructions replace. When this is
    /// `false`, parsing a module that uses them fails validation, and parsing
    /// skips the work it otherwise does up front to support them.
    ///
    /// By default this flag is `true`.
    pub fn legacy_exceptions(&mut self, enable: bool) -> &mut ModuleConfig {
        self.skip_legacy_exceptions = !enable;
        self
    }

    /// Returns a `wasmparser::WasmFeatures` based on the enabled proposals
    /// which should be used for `wasmparser::Parser`` and `wasmparser::Validator`.
    pub(crate) fn get_wasmparser_wasm_features(&self) -> WasmFeatures {
        // Use wasmparser's default feature set (all phase 4+ proposals)
        // This matches what wasm-tools uses and avoids validation bugs
        let mut features = WasmFeatures::default();

        // Enable legacy exception handling to support older wasm modules
        // This is the phase 1 exception handling proposal that uses try/catch/delegate
        // Support this as long as browsers also support it
        if !self.skip_legacy_exceptions {
            features.insert(WasmFeatures::LEGACY_EXCEPTIONS);
        }

        // Enable wide arithmetic proposal (i64.add128, i64.sub128, i64.mul_wide_s, i64.mul_wide_u)
        // This is a pre-Phase 4 proposal, so only enable when unstable features are allowed.
        if !self.only_stable_features {
            features.insert(WasmFeatures::WIDE_ARITHMETIC);
        }

        features
    }

    /// Provide a function that is invoked after successfully parsing a module,
    /// and gets access to data structures that only exist at parse time, such
    /// as the map from indices in the original Wasm to the new walrus IDs.
    ///
    /// This is a good place to parse custom sections that reference things by
    /// index.
    ///
    /// This will never be invoked for modules that are created from scratch,
    /// and are not parsed from an existing Wasm binary.
    ///
    /// Note that only one `on_parse` function may be registered and subsequent
    /// registrations will override the old ones.
    ///
    /// Note that cloning a `ModuleConfig` will result in a config that does not
    /// have an `on_parse` function, even if the original did.
    pub fn on_parse<F>(&mut self, f: F) -> &mut ModuleConfig
    where
        F: Fn(&mut Module, &IndicesToIds) -> Result<()> + Send + Sync + 'static,
    {
        self.on_parse = Some(Box::new(f) as _);
        self
    }

    /// Provide a function that is invoked on source location ID step.
    ///
    /// Note that cloning a `ModuleConfig` will result in a config that does not
    /// have an `on_instr_loc` function, even if the original did.
    pub fn on_instr_loc<F>(&mut self, f: F) -> &mut ModuleConfig
    where
        F: Fn(&usize) -> InstrLocId + Send + Sync + 'static,
    {
        self.on_instr_loc = Some(Box::new(f) as _);
        self
    }

    /// Sets a flag to whether code transform is preverved during parsing.
    ///
    /// By default this flag is `false`.
    pub fn preserve_code_transform(&mut self, preserve: bool) -> &mut ModuleConfig {
        self.preserve_code_transform = preserve;
        self
    }

    /// Provide a function that decides the order defined functions are
    /// emitted, and so numbered, in.
    ///
    /// When a module is emitted, `f` is given every defined function, in
    /// walrus's default order, to reorder in place. Imported functions always
    /// come first in the function index space, so they aren't included.
    ///
    /// The default order is largest function first, so that engines that
    /// compile functions in parallel start on the longest ones early. It is
    /// not guaranteed and may change between releases; give a closure to
    /// depend on a particular order. A stable sort keeps the default order
    /// among functions that compare equal. For example, to give the shortest
    /// function indices to the functions whose index is written most often:
    ///
    /// ```
    /// use std::cmp::Reverse;
    ///
    /// let mut config = walrus::ModuleConfig::new();
    /// config.function_order(|_module, functions| {
    ///     functions.sort_by_key(|f| Reverse(f.uses()));
    /// });
    /// ```
    ///
    /// Note that only one `function_order` function may be registered and
    /// subsequent registrations will override the old ones.
    ///
    /// Unlike `on_parse`, cloning a `ModuleConfig` keeps its `function_order`
    /// function.
    pub fn function_order<F>(&mut self, f: F) -> &mut ModuleConfig
    where
        F: Fn(&Module, &mut [FunctionInfo]) + Send + Sync + 'static,
    {
        self.function_order = Some(Arc::new(f) as _);
        self
    }

    /// Parses an in-memory WebAssembly file into a `Module` using this
    /// configuration.
    pub fn parse(&self, wasm: &[u8]) -> Result<Module> {
        Module::parse(wasm, self)
    }

    /// Parses a WebAssembly file into a `Module` using this configuration.
    pub fn parse_file<P>(&self, path: P) -> Result<Module>
    where
        P: AsRef<Path>,
    {
        Module::from_file_with_config(path, self)
    }
}
