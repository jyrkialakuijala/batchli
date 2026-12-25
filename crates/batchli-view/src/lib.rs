//! The functions that the page calls. Text goes in and out through two buffers in the memory of the module.

mod json;
mod view;

use std::cell::RefCell;
use view::View;

#[derive(Default)]
struct Buffers {
    input: Vec<u8>,
    output: String,
    view: View,
}

thread_local! {
    static ALL: RefCell<Buffers> = RefCell::default();
}

/// Make room for `length` bytes of input, and tell where.
#[no_mangle]
pub extern "C" fn input(length: usize) -> *mut u8 {
    ALL.with_borrow_mut(|a| {
        a.input = vec![0; length];
        a.input.as_mut_ptr()
    })
}

#[no_mangle]
pub extern "C" fn output() -> *const u8 {
    ALL.with_borrow(|a| a.output.as_ptr())
}

/// Forget everything, before the journal is read again from its start.
#[no_mangle]
pub extern "C" fn reset() {
    ALL.with_borrow_mut(|a| a.view = View::default());
}

/// Apply the lines of the journal in the input. The output is empty, or tells what is wrong. Returns its length.
#[no_mangle]
pub extern "C" fn journal() -> usize {
    ALL.with_borrow_mut(|a| {
        let input = std::mem::take(&mut a.input);
        a.output = a.view.add(&String::from_utf8_lossy(&input)).err().unwrap_or_default();
        a.output.len()
    })
}

#[no_mangle]
pub extern "C" fn picture(now: f64, window: f64, bins: usize) -> usize {
    ALL.with_borrow_mut(|a| {
        a.output = a.view.picture(now, window.max(1.0), bins.clamp(1, 2000));
        a.output.len()
    })
}

#[no_mangle]
pub extern "C" fn items(run: f64, most: usize) -> usize {
    ALL.with_borrow_mut(|a| {
        a.output = a.view.items(run as u64, most);
        a.output.len()
    })
}
