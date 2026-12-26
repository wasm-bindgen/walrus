//! Tests the GC of a module with enough functions to walk them in parallel.

use std::fmt::Write;
use walrus::{passes, Module};

const COUNT: usize = 2000;

/// `root` calls every `$used` function, and each of these is the only user of
/// some other items. Nothing uses the `$unused` functions and their items.
fn module() -> Module {
    let mut wat = String::from("(module (table $t 1 funcref) (memory 1)");
    for kind in ["used", "unused"] {
        for i in 0..COUNT {
            write!(
                wat,
                r#"
                (type ${kind}_struct_{i} (struct (field i32) (field (mut i{bits}))))
                (global ${kind}_global_{i} (mut i32) (i32.const {i}))
                (data ${kind}_data_{i} "{i}")
                (elem ${kind}_elem_{i} func ${kind}_leaf_{i})
                (func ${kind}_leaf_{i})
                (func ${kind}_{i} (local (ref null ${kind}_struct_{i}))
                    local.get 0
                    drop
                    global.get ${kind}_global_{i}
                    drop
                    data.drop ${kind}_data_{i}
                    elem.drop ${kind}_elem_{i})"#,
                bits = if i % 2 == 0 { 32 } else { 64 },
            )
            .unwrap();
        }
    }
    wat.push_str("(func (export \"root\")");
    for i in 0..COUNT {
        write!(wat, " call $used_{i}").unwrap();
    }
    wat.push_str("))");
    Module::from_buffer(&wat::parse_str(&wat).unwrap()).unwrap()
}

#[test]
fn keeps_only_used_items() {
    let mut module = module();
    assert_eq!(module.funcs.iter().count(), 4 * COUNT + 1);

    passes::gc::run(&mut module);

    assert_eq!(module.funcs.iter().count(), 2 * COUNT + 1);
    assert_eq!(module.globals.iter().count(), COUNT);
    assert_eq!(module.data.iter().count(), COUNT);
    assert_eq!(module.elements.iter().count(), COUNT);
    let names = module.funcs.iter().filter_map(|f| f.name.as_deref());
    assert!(names.into_iter().all(|name| !name.starts_with("unused")));

    let wasm = module.emit_wasm();
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all())
        .validate_all(&wasm)
        .unwrap();
}
