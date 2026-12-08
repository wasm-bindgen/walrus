// The source of rust_types.wasm, whose types are Rust's, as rustc 1.99.0
// writes them. The caller owns the values, so that no code of `alloc` is
// needed, and only this crate's object is linked:
//
//   rustc --target wasm32-unknown-unknown --crate-type cdylib -C debuginfo=2 \
//     -C opt-level=0 -C panic=abort --remap-path-prefix=$PWD=/src \
//     --emit=obj rust_types.rs -o /tmp/rust_types.o
//   wasm-ld --no-entry --export=run --export=user_types /tmp/rust_types.o -o rust_types.wasm
//
// rust_types_1_100.wasm is built the same way with rustc 1.100.0-beta.7.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, rc::Rc, string::String, vec::Vec};
use core::hint::black_box;
use core::mem::forget;
use core::ptr::read;

pub struct Order<'a> {
    pub item: &'a str,
    pub quantity: u32,
}

pub enum Shape {
    Circle(f32),
    Rect { w: u32, h: u32 },
    Empty,
}

#[repr(u64)]
pub enum Big {
    Small(u8) = 7,
    Large = 1 << 40,
}

pub struct Values<'a> {
    numbers: Vec<u32>,
    text: String,
    shared: Rc<u32>,
    order: Box<Order<'a>>,
    slice: &'a [u32],
}

#[no_mangle]
pub extern "C" fn run(values: &Values, n: u32) -> u32 {
    let numbers: Vec<u32> = unsafe { read(&values.numbers) };
    let text: String = unsafe { read(&values.text) };
    let shared: Rc<u32> = unsafe { read(&values.shared) };
    let order: Box<Order> = unsafe { read(&values.order) };
    let slice: &[u32] = values.slice;
    let first: Option<&u32> = slice.first();
    let shape = if n > 0 {
        Shape::Rect { w: n, h: 2 }
    } else {
        Shape::Empty
    };
    let big = if n > 1 { Big::Large } else { Big::Small(3) };
    let deep: &&&u32 = &&&n;
    let raw: *const u32 = &n;
    black_box((
        &numbers, &text, &shared, &order, first, &shape, &big, deep, raw,
    ));
    forget((numbers, text, shared, order));
    n
}

// This crate's own types with the names of standard ones, which are
// structs like any other.
mod user {
    pub struct Cell<T> {
        pub value: T,
        pub visited: bool,
    }

    pub struct String {
        pub len: u32,
        pub bytes: [u8; 4],
    }
}

#[no_mangle]
pub extern "C" fn user_types(n: u32) -> u32 {
    let cell = user::Cell {
        value: n,
        visited: n > 1,
    };
    let string = user::String {
        len: n,
        bytes: [1, 2, 3, 4],
    };
    black_box((&cell, &string));
    n
}

// Never called, but `alloc` needs one.
struct NoAlloc;

unsafe impl core::alloc::GlobalAlloc for NoAlloc {
    unsafe fn alloc(&self, _: core::alloc::Layout) -> *mut u8 {
        core::ptr::null_mut()
    }
    unsafe fn dealloc(&self, _: *mut u8, _: core::alloc::Layout) {}
}

#[global_allocator]
static ALLOCATOR: NoAlloc = NoAlloc;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}
