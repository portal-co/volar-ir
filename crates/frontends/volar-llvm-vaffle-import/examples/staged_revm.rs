// Probe: staged import of the revm wasm32 module through ImportSession.
// Splits the import graph into stages (entry first, then callee batches)
// by draining the entry's own function first, then re-entering with
// progressively deeper entries — the session resolves cross-stage calls
// by name via accumulated exports.
use inkwell::context::Context;
use inkwell::memory_buffer::MemoryBuffer;
use volar_llvm_vaffle_import::{ImportSession, LlvmImportConfig};

fn main() {
    let path = std::env::args().nth(1).expect("ll path");
    let ll = std::fs::read_to_string(&path).expect("ll");
    let context = Context::create();
    let module = context
        .create_module_from_ir(MemoryBuffer::create_from_memory_range_copy(
            ll.as_bytes(),
            "revm.ll",
        ))
        .expect("LLVM IR parses");
    let started = std::time::Instant::now();
    let config = LlvmImportConfig::default()
        .with_max_dispatch_candidates(1024)
        // The word-freeze fixpoint: a stage's import retries with the
        // grown taint set until no unaligned access through a word-celled
        // storage remains (or the pass cap fires). Byte cells everywhere
        // would sidestep the retry but inflate every later stage.
        // .with_word_freeze() is implicit — see import_with_word_freeze.
        .with_reachable_unreachable_zeros()
        .with_circuit_helpers(volar_llvm_vaffle_import::CircuitHelperMode::Extract);
    let mut session = ImportSession::new(config);
    match session.import_with_word_freeze(&module, &["revm_run"]) {
        Ok(vaffle) => {
            let mut n_blocks = 0usize;
            let mut n_values = 0usize;
            for f in &vaffle.funcs {
                if let vaffle::FuncDecl::Body(b) = f {
                    n_blocks += b.blocks.len();
                    n_values += b.values.len();
                }
            }
            eprintln!(
                "staged import OK in {:?}: {} funcs, {n_blocks} blocks, {n_values} values",
                started.elapsed(),
                vaffle.funcs.len()
            );
        }
        Err(e) => {
            eprintln!("staged import FAILED: {e:?}");
            std::process::exit(1);
        }
    }
}
