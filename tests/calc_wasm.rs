use std::io::Read;

use brain::text::calc::{LineKind, calc_blocks, eval_note};
use flate2::read::GzDecoder;

const WASM_GZ: &[u8] = include_bytes!("../src/serve/ui/calc.wasm.gz");

const NOTE: &str = "# Budget\n\n```calc\nhosting = 300 EUR\nhosting * 12 // a year\n// a comment\nMonthly costs for the site\n1 / 0\n50 EUR\ntotal\n```\n\nProse between blocks.\n\n```calc\n# costs\nhosting / 30\n20% of 3,500\n5 km + 300 m\n1 kg to lb\n2^64\nsqrt 2\n1/3\n1 +\n\ntotal\n```\n";

/// Each line as the wasm module reports it: kind letter, output and source
fn wasm_lines(note: &str) -> Vec<Vec<(String, String, String)>> {
    let mut wasm = Vec::new();
    GzDecoder::new(WASM_GZ).read_to_end(&mut wasm).unwrap();
    let engine = wasmi::Engine::default();
    let module = wasmi::Module::new(&engine, &wasm).unwrap();
    let mut store = wasmi::Store::new(&engine, ());
    let mut linker = wasmi::Linker::<()>::new(&engine);
    // The interpreter loads fend's units slower than the 50 ms limit, so the clock stands still
    linker.func_wrap("env", "now", || 0.0f64).unwrap();
    let instance = linker.instantiate_and_start(&mut store, &module).unwrap();
    let memory = instance.get_memory(&store, "memory").unwrap();
    let alloc = instance
        .get_typed_func::<u32, u32>(&store, "alloc")
        .unwrap();
    let eval = instance
        .get_typed_func::<(u32, u32), u32>(&store, "eval")
        .unwrap();
    let out = instance.get_typed_func::<(), u32>(&store, "out").unwrap();

    let input = calc_blocks(note).join("\0");
    let at = alloc
        .call(&mut store, u32::try_from(input.len()).unwrap())
        .unwrap();
    memory
        .write(&mut store, usize::try_from(at).unwrap(), input.as_bytes())
        .unwrap();
    let len = eval
        .call(&mut store, (at, u32::try_from(input.len()).unwrap()))
        .unwrap();
    let at = out.call(&mut store, ()).unwrap();
    let mut bytes = vec![0u8; usize::try_from(len).unwrap()];
    memory
        .read(&store, usize::try_from(at).unwrap(), &mut bytes)
        .unwrap();
    let text = String::from_utf8(bytes).unwrap();

    let mut blocks: Vec<&str> = text.split('\x1d').collect();
    assert_eq!(
        blocks.pop(),
        Some(""),
        "the output ends with a block separator"
    );
    blocks
        .into_iter()
        .map(|block| {
            let mut records: Vec<&str> = block.split('\x1e').collect();
            assert_eq!(
                records.pop(),
                Some(""),
                "a block ends with a record separator"
            );
            records
                .into_iter()
                .map(|record| {
                    let fields: Vec<&str> = record.split('\x1f').collect();
                    assert_eq!(fields.len(), 3, "{record:?}");
                    (fields[0].into(), fields[1].into(), fields[2].into())
                })
                .collect()
        })
        .collect()
}

#[test]
fn the_wasm_module_gives_the_server_results() {
    let native: Vec<Vec<(String, String, String)>> = eval_note(NOTE)
        .into_iter()
        .map(|block| {
            block
                .into_iter()
                .map(|line| {
                    let kind = match line.kind {
                        LineKind::Blank => "b",
                        LineKind::Comment => "c",
                        LineKind::Text => "t",
                        LineKind::Value => "v",
                        LineKind::Error => "e",
                    };
                    (kind.into(), line.output.unwrap_or_default(), line.source)
                })
                .collect()
        })
        .collect();
    assert_eq!(native.len(), 2);
    assert_eq!(native[1][1].1, "10 EUR");
    assert_eq!(wasm_lines(NOTE), native);
}

#[test]
fn the_wasm_module_is_at_most_200_kb_gzipped() {
    assert!(WASM_GZ.len() <= 200_000, "{} bytes", WASM_GZ.len());
}
