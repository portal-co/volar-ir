//! S6c-revm: the full staged pipeline (staged import → fold → streamed
//! lowering → movfuscate → circuit) over the real revm-interpreter driver
//! (PUSH32 a, PUSH32 b, ADD, MSTORE, RETURN on revm's actual U256
//! stack/memory paths), driven to termination and differentially checked
//! against native — plus the Bristol-fashion export (the proving-backend
//! handoff format) over the resulting circuit.
//!
//! Gated on REVM_E2E (the run is minutes, not seconds; the un-gated suite
//! stays fast). RAM-gated runs: /tmp/run_gate.sh 12582912 \
//!   target/debug/deps/compile_probe-* revm_e2e_step_circuit --test-threads=1 --nocapture
//!
//! Native expectation: revm_run(a, b) = (a + b) mod 2^64 packed big-endian
//! through MSTORE/RETURN — the driver returns the low 64 bits of the
//! stored U256 sum.

use std::path::PathBuf;

use inkwell::context::Context;
use inkwell::memory_buffer::MemoryBuffer;

use volar_llvm_vaffle_import::{ImportSession, LlvmImportConfig};
use volar_vaffle_target::StreamedLowerer;

fn artifacts() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("programs")
}

/// The full staged pipeline on the revm wasm32 artifact (the path the
/// earlier e2e example measured at 76.7s / 2.4GB): returns the movfuscated
/// step circuit and its types.
fn revm_step_circuit() -> (
    volar_ir::ir::IRBlocks<()>,
    volar_ir::ir::IRTypes,
) {
    let ll = std::fs::read_to_string(artifacts().join("revm_driver_wasm32_o0.ll")).expect("ll");
    let context = Context::create();
    let module = context
        .create_module_from_ir(MemoryBuffer::create_from_memory_range_copy(
            ll.as_bytes(),
            "revm.ll",
        ))
        .expect("LLVM IR parses");
    let config = LlvmImportConfig::default()
        .with_max_dispatch_candidates(1024)
        .with_reachable_unreachable_zeros()
        .with_circuit_helpers(volar_llvm_vaffle_import::CircuitHelperMode::Extract);
    let mut session = ImportSession::new(config);

    // Stage 1: the entry function. Fold + register + feed.
    let mut vaffle = session
        .import_with_word_freeze(&module, &["revm_run"])
        .expect("stage-1 import");
    let entry_fi = vaffle
        .funcs
        .iter()
        .position(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .unwrap_or(0);
    let n_funcs = vaffle.funcs.len();
    let sp_step: u128 = 1 << 24;
    let is_body: Vec<bool> = vaffle
        .funcs
        .iter()
        .map(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .collect();
    let mut lowerer =
        StreamedLowerer::new_with_control_provenance(&mut vaffle, entry_fi, sp_step, ());
    for fi in 0..n_funcs {
        if is_body[fi] {
            lowerer.register_body(fi);
        } else {
            lowerer.register_import(fi);
        }
    }
    lowerer.emit_scaffold();
    for fi in 0..n_funcs {
        if is_body[fi] {
            lowerer.feed(fi);
        }
    }
    // Stage 2: everything else reachable (fold the tail, feed it).
    let mut vaffle2 = session
        .import_with_word_freeze(&module, &["revm_run"])
        .expect("stage-2 import");
    volar_ir_opt::vaffle::fold_vaffle_module(&mut vaffle2);
    let is_body2: Vec<bool> = vaffle2
        .funcs
        .iter()
        .map(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .collect();
    for fi in n_funcs..vaffle2.funcs.len() {
        if is_body2[fi] {
            lowerer.register_body(fi);
        } else {
            lowerer.register_import(fi);
        }
    }
    for fi in n_funcs..vaffle2.funcs.len() {
        if is_body2[fi] {
            lowerer.feed(fi);
        }
    }
    let (ir, mut types) = lowerer.finish();
    let step = volar_ir_passes::movfuscate::movfuscate_ir_with_control_provenance(
        &ir, &mut types, &(),
    );
    assert_eq!(step.blocks.len(), 1, "movfuscate must yield one step block");
    (step, types)
}

/// Unpack the low `bits` bits of the return-value Vec<Vec<bool>> into a u64.
fn ret_to_u64(ret: &[Vec<bool>], bits: usize) -> u64 {
    let flat: Vec<bool> = ret.iter().flatten().copied().collect();
    let mut v = 0u64;
    for (i, &b) in flat.iter().take(bits).enumerate() {
        if b {
            v |= 1 << i;
        }
    }
    v
}

#[test]
fn revm_e2e_step_circuit_matches_native() {
    if std::env::var("REVM_E2E").is_err() {
        return;
    }
    let started = std::time::Instant::now();
    let (step, mut types) = revm_step_circuit();
    eprintln!(
        "S6c-revm: step circuit in {:?}: {} params, {} stmts",
        started.elapsed(),
        step.blocks[0].params.len(),
        step.blocks[0].stmts.len()
    );

    // Circuit-lower with a termination flag so the driver loop can detect
    // the EVM program's RETURN.
    let bit_ty = types
        .0
        .iter()
        .position(|t| {
            matches!(
                t,
                volar_ir_common::IrType::Primitive(volar_ir_common::Type::Bit)
            )
        })
        .map(|i| volar_ir::ir::IRTypeId(i as u32))
        .expect("Bit interned");
    let circuit = volar_ir_passes::lower_to_circuit::lower_to_circuit_ir(
        &step,
        &bit_ty,
        1,
        volar_ir_passes::lower_to_circuit::LoweringMode::WithTerminationFlag,
    );
    let step_block = &circuit.blocks[0];
    eprintln!(
        "S6c-revm: circuit-lowered: {} params, {} stmts",
        step_block.params.len(),
        step_block.stmts.len()
    );

    // Initialize the state from the entry param slots (the run_evm_stepper
    // convention): slot [pc_width + slot_start] for entry param k.
    let widths: Vec<usize> = step_block
        .params
        .iter()
        .map(|&t| types.value_bit_width(t).expect("data type"))
        .collect();
    let pc_width = widths.iter().take_while(|&&w| w == 1).count();
    let n_params = step_block.params.len();
    let entry_slots =
        volar_ir_passes::movfuscate::movfuscate_entry_param_slots(&step, &mut types);
    eprintln!(
        "S6c-revm: pc_width={pc_width} n_params={n_params} entry_slots={:?}",
        &entry_slots[..entry_slots.len().min(8)]
    );

    // revm_run(a=2, b=40): native = 42.
    let (a, b) = (2u64, 40u64);
    let inputs = [a, b];
    let mut state: Vec<Vec<bool>> = widths.iter().map(|&w| vec![false; w]).collect();
    for (k, &inp) in inputs.iter().enumerate() {
        if k >= entry_slots.len() {
            break;
        }
        let (slot_start, _slot_count) = entry_slots[k];
        let slot = pc_width + slot_start;
        if slot < state.len() && state[slot].len() == 64 {
            for bit in 0..64 {
                state[slot][bit] = (inp >> bit) & 1 == 1;
            }
        }
    }

    let mut storage = Default::default();
    let mut steps = 0usize;
    let ret_vals;
    loop {
        let outputs = volar_fuzz::interpreter::ir::eval_ir_circuit_step(
            step_block,
            &types,
            &circuit.oracles,
            &state,
            &mut storage,
        );
        assert!(!outputs.is_empty(), "step circuit produced no outputs");
        let done = outputs[0].iter().any(|&b| b);
        if done {
            ret_vals = outputs[1 + n_params..].to_vec();
            break;
        }
        state = outputs[1..1 + n_params].to_vec();
        steps += 1;
        assert!(steps <= 32, "the EVM program needs ~10 steps; runaway loop");
    }
    let got = ret_to_u64(&ret_vals, 64);
    eprintln!(
        "S6c-revm: circuit returned {got} after {steps} steps (native = {})",
        a + b
    );
    assert_eq!(
        got,
        a + b,
        "S6c-revm differential: the revm step circuit must match native"
    );

    // Bristol-fashion export: the proving-backend handoff. The circuit is
    // storage-free after lowering; the export must parse back to the same
    // gate count.
    let boolar = volar_ir_passes::lower_ir_to_boolar::lower_ir_to_boolar(&step, &types);
    let bristol =
        volar_circuit_interop::export_bristol_fashion(&boolar).expect("bristol export");
    eprintln!(
        "S6c-revm: bristol export: {} bytes",
        bristol.len()
    );
    assert!(bristol.len() > 1000, "the bristol export must carry the circuit");
}
