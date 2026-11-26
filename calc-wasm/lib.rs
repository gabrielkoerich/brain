//! The editor's calc engine: `src/text/calc.rs` built for `wasm32-unknown-unknown` with a byte ABI,
//! so the page needs no generated glue. `just wasm` builds it into `src/serve/ui/calc.wasm.gz`

#[path = "../src/text/calc.rs"]
mod calc;

use std::cell::RefCell;

thread_local! {
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// A buffer of `len` bytes the page writes the input into
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/**
 * Takes the buffer from `alloc`: the text of each `calc` block, with `\0` between blocks. Writes
 * one record per line, its kind letter, `\x1f`, the output, `\x1f`, the source and `\x1e`, with
 * `\x1d` after each block, and returns the length. `out` then points at the records.
 *
 * # Safety
 *
 * `ptr` and `len` come from one `alloc` call, and the buffer is freed here
 **/
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eval(ptr: *mut u8, len: usize) -> usize {
    let input = unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) };
    let text = String::from_utf8_lossy(&input);
    let mut engine = calc::Calc::new();
    let mut out = Vec::new();
    for block in text.split('\0') {
        for line in engine.eval_block(block) {
            let kind = match line.kind {
                calc::LineKind::Blank => 'b',
                calc::LineKind::Comment => 'c',
                calc::LineKind::Text => 't',
                calc::LineKind::Value => 'v',
                calc::LineKind::Error => 'e',
            };
            out.extend_from_slice(
                format!(
                    "{kind}\x1f{}\x1f{}\x1e",
                    line.output.unwrap_or_default(),
                    line.source
                )
                .as_bytes(),
            );
        }
        out.push(0x1d);
    }
    let len = out.len();
    OUT.with(|cell| *cell.borrow_mut() = out);
    len
}

/// Where the result of the last `eval` starts
#[unsafe(no_mangle)]
pub extern "C" fn out() -> *const u8 {
    OUT.with(|cell| cell.borrow().as_ptr())
}
