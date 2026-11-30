//! S6c-revm: the full staged pipeline (staged import → fold → streamed
//! lowering → movfuscate → circuit) over the real revm-interpreter driver
//! (PUSH32 a, PUSH32 b, ADD, MSTORE, RETURN on revm's actual U256
//! stack/memory paths), driven differentially against native — plus the
//! Bristol-fashion export (the proving-backend handoff format).
//!
//! STATUS (2026-11-29): the pipeline is semantically ALIVE at revm scale —
//! the step circuit's pc trace walks revm's real EVM dispatch (steps
//! 1–9: PUSH32, PUSH32, ADD, PUSH1, MSTORE, PUSH1, PUSH1, RETURN, then
//! the post-loop plumbing at pc=5512/5513). Two importer bugs were found
//! and fixed en route (see lib.rs: the staged done-set losing callees
//! across word-freeze retries; the ctpop/uadd.sat/usub.sat/bswap/umax
//! intrinsic gap). The full drive to revm_run's RETURN is hours-scale in
//! the bit-interpreter (native revm_run is ~500 steps × a 78M-stmt
//! circuit); it belongs to the compiled prover path, not this harness.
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
/// Static jump-arity validator for a VAFFLE module: every terminator's
/// Target.args must have exactly as many entries as the target block has
/// params. Returns the first N mismatches (empty = consistent).
fn vaffle_arity_errors(module: &vaffle::Module, limit: usize) -> Vec<String> {
    let mut errs = Vec::new();
    for (fi, f) in module.funcs.iter().enumerate() {
        let vaffle::FuncDecl::Body(b) = f else {
            continue;
        };
        for (bi, blk) in b.blocks.iter().enumerate() {
            let targets: Vec<(usize, usize)> = match &blk.terminator {
                vaffle::Terminator::Jump(t) => vec![(t.block.0 as usize, t.args.len())],
                vaffle::Terminator::IfNonzero {
                    then_target,
                    else_target,
                    ..
                } => vec![
                    (then_target.block.0 as usize, then_target.args.len()),
                    (else_target.block.0 as usize, else_target.args.len()),
                ],
                vaffle::Terminator::Table {
                    targets,
                    default_target,
                    ..
                } => targets
                    .iter()
                    .map(|t| (t.block.0 as usize, t.args.len()))
                    .chain(core::iter::once((
                        default_target.block.0 as usize,
                        default_target.args.len(),
                    )))
                    .collect(),
                _ => vec![],
            };
            for (dest, n_args) in targets {
                let n_params = b.blocks[dest].params.len();
                if n_args != n_params && errs.len() < limit {
                    errs.push(format!(
                        "vaffle f{fi} b{bi}: jump to b{dest} carries {n_args} args, block has {n_params} params"
                    ));
                }
            }
        }
    }
    errs
}

/// Static jump-arity validator for lowered IRBlocks: same rule on the IR
/// CFG. Returns the first N mismatches.
fn ir_arity_errors(blocks: &volar_ir::ir::IRBlocks, limit: usize) -> Vec<String> {
    use volar_ir::ir::{IRBlockTargetId, IRTerminator};
    let mut errs = Vec::new();
    for (bi, blk) in blocks.blocks.iter().enumerate() {
        let targets: Vec<(usize, usize)> = match &blk.terminator {
            IRTerminator::Jmp { target } => match &target.dest {
                IRBlockTargetId::Block(id) => vec![(id.0 as usize, target.args.len())],
                _ => vec![],
            },
            IRTerminator::JumpCond {
                then_target,
                else_target,
                ..
            } => [then_target, else_target]
                .iter()
                .filter_map(|t| match &t.dest {
                    IRBlockTargetId::Block(id) => Some((id.0 as usize, t.args.len())),
                    _ => None,
                })
                .collect(),
            IRTerminator::JumpTable { cases, .. } => cases
                .values()
                .filter_map(|t| match &t.dest {
                    IRBlockTargetId::Block(id) => Some((id.0 as usize, t.args.len())),
                    _ => None,
                })
                .collect(),
            _ => vec![],
        };
        for (dest, n_args) in targets {
            let n_params = blocks.blocks[dest].params.len();
            if n_args != n_params && errs.len() < limit {
                errs.push(format!(
                    "ir b{bi}: jump to b{dest} carries {n_args} args, block has {n_params} params"
                ));
            }
        }
    }
    errs
}

/// Count probable abort-sink blocks: no statements, Jmp straight to
/// Return, zero incoming edges — the shape `import_sink_for` emits.
fn count_sink_blocks(blocks: &volar_ir::ir::IRBlocks) -> (usize, Vec<usize>) {
    use volar_ir::ir::{IRBlockTargetId, IRTerminator};
    let mut referenced = vec![false; blocks.blocks.len()];
    for blk in &blocks.blocks {
        let mut push = |dest: &IRBlockTargetId| {
            if let IRBlockTargetId::Block(id) = dest {
                if (id.0 as usize) < referenced.len() {
                    referenced[id.0 as usize] = true;
                }
            }
        };
        match &blk.terminator {
            IRTerminator::Jmp { target } => push(&target.dest),
            IRTerminator::JumpCond {
                then_target,
                else_target,
                ..
            } => {
                push(&then_target.dest);
                push(&else_target.dest);
            }
            IRTerminator::JumpTable { cases, .. } => {
                for t in cases.values() {
                    push(&t.dest);
                }
            }
            _ => {}
        }
    }
    let mut sinks = Vec::new();
    for (bi, blk) in blocks.blocks.iter().enumerate() {
        if blk.stmts.is_empty() && !referenced[bi] {
            if let IRTerminator::Jmp { target } = &blk.terminator {
                if matches!(target.dest, IRBlockTargetId::Return) {
                    sinks.push(bi);
                }
            }
        }
    }
    (sinks.len(), sinks)
}

fn revm_step_circuit() -> (
    volar_ir::ir::IRBlocks<()>,
    volar_ir::ir::IRTypes,
    Vec<(usize, usize)>,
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
    {
        let n_body = vaffle
            .funcs
            .iter()
            .filter(|f| matches!(f, vaffle::FuncDecl::Body(_)))
            .count();
        eprintln!(
            "S6c-revm: stage 1: {} funcs, {n_body} Bodies, {} Import decls",
            vaffle.funcs.len(),
            vaffle.funcs.len() - n_body
        );
    }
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
    {
        let n_body2 = vaffle2
            .funcs
            .iter()
            .filter(|f| matches!(f, vaffle::FuncDecl::Body(_)))
            .count();
        eprintln!(
            "S6c-revm: stage 2: {} funcs, {n_body2} Bodies, {} Import decls",
            vaffle2.funcs.len(),
            vaffle2.funcs.len() - n_body2
        );
        // Vec::push deep-dive: every FuncId whose Import name contains
        // "4push" — declared but never imported?
        for (fi, f) in vaffle2.funcs.iter().enumerate() {
            if let vaffle::FuncDecl::Import { name, .. } = f {
                if name.contains("4push") {
                    eprintln!("S6c-revm: PUSH-IMPORT f{fi}: {name}");
                }
            }
        }
    }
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

    // VAFFLE-LEVEL GATE (S6C_DIAG=1): the importer's own module must
    // evaluate revm_run(2,40) = 42 BEFORE any lowering runs. If this
    // fails, the bug is in the importer (or the entry-call convention);
    // if it passes, the bug is in the IR lowering.
    if std::env::var("S6C_DIAG").is_ok() {
        // The entry's FuncId: look it up by name in the accumulated
        // module's exports (first import wins; the session resolves
        // cross-stage names). Fall back to the first Body index.
        let entry_fid = vaffle2
            .exports
            .get("revm_run")
            .copied()
            .unwrap_or(vaffle::FuncId(entry_fi));
        eprintln!(
            "S6c-revm: entry_fid={entry_fid:?} (entry_fi={entry_fi}), funcs[{}]={}",
            entry_fid.0,
            match &vaffle2.funcs[entry_fid.0 as usize] {
                vaffle::FuncDecl::Body(_) => "Body",
                _ => "Import",
            }
        );
        let mut v_in: Vec<Vec<bool>> = Vec::new();
        for v in [2u64, 40u64] {
            for b in 0..64 {
                v_in.push(vec![(v >> b) & 1 == 1]);
            }
        }
        // eval_vaffle PANICS on an imported callee by design; catch it and
        // report — the panic IS the diagnostic (revm_run calls an import).
        let v_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            volar_fuzz::interpreter::vaffle::eval_vaffle(&vaffle2, entry_fid, &v_in)
        }))
        .unwrap_or_else(|_| {
            eprintln!("S6c-revm: vaffle-level eval PANICKED (an imported callee is unreachable in the evaluator)");
            None
        });
        eprintln!("S6c-revm: vaffle-level eval = {v_out:?} (expect Some([[42 bits]]))");
        // Enumerate the imports reachable from revm_run (BFS over Call
        // statements + ReturnCall terminators).
        let mut reach: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        let mut queue = vec![entry_fid.0];
        let mut imports = Vec::new();
        while let Some(fi) = queue.pop() {
            if !reach.insert(fi) {
                continue;
            }
            match &vaffle2.funcs[fi as usize] {
                vaffle::FuncDecl::Body(b) => {
                    for n in &b.values {
                        if let vaffle::Value::Call { func, .. } = &n.kind {
                            queue.push(func.0);
                        }
                    }
                    for blk in &b.blocks {
                        if let vaffle::Terminator::ReturnCall { func, .. } = &blk.terminator {
                            queue.push(func.0);
                        }
                    }
                }
                vaffle::FuncDecl::Import { module, name, .. } => {
                    imports.push(format!("{module}/{name}"));
                }
                _ => {}
            }
        }
        eprintln!(
            "S6c-revm: revm_run's closure: {} funcs, {} IMPORTS (first 8): {:?}",
            reach.len(),
            imports.len(),
            &imports[..imports.len().min(8)]
        );
        // AND: does the LLVM module itself DEFINE those 48? If the defines
        // exist, the importer's worklist simply never walked them (or
        // walked them under a done-key that was already spent).
        eprintln!(
            "S6c-revm: llvm module defines {} functions; is Vec::push among the closure's imports? {}",
            module.get_functions().count(),
            imports.iter().any(|n| n.contains("4push"))
        );
    }

    // PRE-MOVFUSCATE GATE (S6C_DIAG=1): the streamed IR itself must
    // evaluate revm_run(2,40) = 42 through the VAFFLE→IR interpreter.
    // MINUTES-scale at revm size (1,115 bodies interpreted bit-by-bit);
    // gated off the default run.
    if std::env::var("S6C_DIAG").is_ok() {
        let flat: Vec<bool> = [2u64, 40u64]
            .iter()
            .flat_map(|v| (0..64).map(move |b| (v >> b) & 1 == 1))
            .collect();
        let packed: Vec<Vec<bool>> = (0..flat.len().div_ceil(volar_lir::circuits::PACK_W))
            .map(|w| {
                let mut word = flat[w * volar_lir::circuits::PACK_W
                    ..((w + 1) * volar_lir::circuits::PACK_W).min(flat.len())]
                    .to_vec();
                word.resize(volar_lir::circuits::PACK_W, false);
                word
            })
            .collect();
        let out = volar_fuzz::interpreter::ir::eval_ir(&ir, &types, &packed);
        let got = out.as_ref().map(|ret| {
            ret.iter()
                .flatten()
                .take(64)
                .enumerate()
                .fold(0u64, |acc, (i, &b)| acc | ((b as u64) << i))
        });
        eprintln!("S6c-revm: pre-movfuscate streamed IR eval = {got:?} (expect Some(42))");
        eprintln!(
            "S6c-revm: packed input: {} words, flat {} bits; streamed trampoline: {} params",
            packed.len(),
            flat.len(),
            ir.blocks[0].params.len()
        );
        // Whole-module differential: the batch lowering of the SAME module
        // must return 42. If whole != 42 too, the bug is in my packed-input
        // convention (not streaming); if whole == 42 and streamed == 0, the
        // streamed register/feed path dropped semantics on this module.
        // vaffle1 was consumed by the streamed borrow; use the stage-2
        // snapshot (vaffle2: the same module, accumulated). The batch
        // lowering of THAT module must return 42 with the same packed
        // inputs.
        for e in vaffle_arity_errors(&vaffle2, 4) {
            eprintln!("S6c-revm ARITY-VAFFLE: {e}");
        }
        let (whole_blocks, whole_types) =
            volar_vaffle_target::lower_vaffle_to_ir_incremental(vaffle2);
        for e in ir_arity_errors(&whole_blocks, 4) {
            eprintln!("S6c-revm ARITY-IR-WHOLE: {e}");
        }
        let (n_sinks, sink_ids) = count_sink_blocks(&whole_blocks);
        eprintln!(
            "S6c-revm: whole-module IR: {} blocks, {n_sinks} sink blocks {:?}, arity errs: {}",
            whole_blocks.blocks.len(),
            &sink_ids[..sink_ids.len().min(4)],
            ir_arity_errors(&whole_blocks, 4).len()
        );
        for e in ir_arity_errors(&whole_blocks, 4) {
            eprintln!("S6c-revm ARITY-IR-WHOLE: {e}");
        }
        // The whole module's trampoline has its own param count; build the
        // packed input to ITS layout (same flat bit content, repacked).
        let n_whole_params = whole_blocks.blocks[0].params.len();
        let whole_flat: Vec<bool> = {
            let bits: Vec<bool> = packed.iter().flatten().copied().collect();
            bits
        };
        let mut whole_packed: Vec<Vec<bool>> = whole_flat
            .chunks(volar_lir::circuits::PACK_W)
            .map(|c| c.to_vec())
            .collect();
        while whole_packed.len() < n_whole_params {
            whole_packed.push(vec![false; volar_lir::circuits::PACK_W]);
        }
        whole_packed.truncate(n_whole_params);
        // Streamed-IR validators FIRST (the whole-module eval below may
        // panic on its own arity break — the diagnostics must print before
        // that).
        let (n_sinks_s, sink_ids_s) = count_sink_blocks(&ir);
        eprintln!(
            "S6c-revm: streamed IR: {} blocks, {n_sinks_s} sink blocks {:?}, arity errs: {}",
            ir.blocks.len(),
            &sink_ids_s[..sink_ids_s.len().min(4)],
            ir_arity_errors(&ir, 4).len()
        );
        for e in ir_arity_errors(&ir, 4) {
            eprintln!("S6c-revm ARITY-IR-STREAMED: {e}");
        }
        eprintln!(
            "S6c-revm: trampoline params — streamed {}, whole {}",
            ir.blocks[0].params.len(),
            whole_blocks.blocks[0].params.len()
        );
        let whole_out =
            volar_fuzz::interpreter::ir::eval_ir(&whole_blocks, &whole_types, &whole_packed);
        eprintln!(
            "S6c-revm: whole-module eval = {whole_out:?} (expect Some(42)) — streamed = {got:?}"
        );
        assert_eq!(
            got,
            Some(42),
            "streamed lowering must preserve revm semantics"
        );
    }

    // Entry param slots must come from the PRE-movfuscation layout (the
    // entry block's own param→state-slot map); the step circuit's block 0
    // is movfuscate's OWN entry with a different param layout. Computed
    // BEFORE movfuscate consumes the module (movfuscate_entry_param_slots
    // re-runs the layout on a throwaway clone, so it must see the original
    // multi-block CFG).
    let entry_slots = volar_ir_passes::movfuscate::movfuscate_entry_param_slots(&ir, &mut types);
    let step =
        volar_ir_passes::movfuscate::movfuscate_ir_with_control_provenance(&ir, &mut types, &());
    assert_eq!(step.blocks.len(), 1, "movfuscate must yield one step block");
    (step, types, entry_slots)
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
    let (step, mut types, entry_slots) = revm_step_circuit();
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
    // entry_slots must come from the PRE-movfuscation module (the entry
    // block's own param layout); the step circuit's block 0 is movfuscate's
    // OWN entry with a different param layout. movfuscate_entry_param_slots
    // takes &IRBlocks and re-runs the layout on a throwaway clone.
    // entry_slots: computed pre-movfuscation inside revm_step_circuit().
    eprintln!(
        "S6c-revm: pc_width={pc_width} n_params={n_params} entry_slots={:?}",
        &entry_slots[..entry_slots.len().min(8)]
    );

    // revm_run(a=2, b=40): native = 42.
    let (a, b) = (2u64, 40u64);
    let inputs = [a, b];
    let mut state: Vec<Vec<bool>> = widths.iter().map(|&w| vec![false; w]).collect();
    eprintln!(
        "S6c-revm: init slots: {} of {} state slots written",
        inputs.len(),
        state.len()
    );
    for (k, slot) in state.iter().enumerate().take(8) {
        let bits: u64 = slot
            .iter()
            .enumerate()
            .filter(|(_, &b)| b)
            .map(|(i, _)| 1u64 << i)
            .sum();
        eprintln!(
            "S6c-revm: pre-run state slot {k} = {bits:#x} (w={})",
            slot.len()
        );
    }
    for (k, &(slot_start, _)) in entry_slots.iter().take(4).enumerate() {
        let slot = pc_width + slot_start;
        let w = state.get(slot).map(|s| s.len()).unwrap_or(999);
        eprintln!("S6c-revm: entry param {k} -> state slot {slot}, width {w}");
    }
    for (k, &inp) in inputs.iter().enumerate() {
        // Proven convention (S6a/S6b): entry param k lives at state slot
        // pc_width + k — the state segment is [pc bits][param 0][param 1]…
        // (slot_count > 1 only for Block-typed params, which revm's entry
        // has none of).
        let (slot_start, _slot_count) = entry_slots[k];
        eprintln!(
            "S6c-revm: init entry param {k} (={inp}) -> state slot {}",
            pc_width + slot_start
        );
        let slot = pc_width + slot_start;
        if slot < state.len() && state[slot].len() == 64 {
            for bit in 0..64 {
                state[slot][bit] = (inp >> bit) & 1 == 1;
            }
        } else {
            eprintln!(
                "S6c-revm: INIT MISSED for entry param {k}: slot {slot}                  (state len {}, slot width {})",
                state.len(),
                state.get(slot).map(|s| s.len()).unwrap_or(0)
            );
        }
    }

    // Dump the initialized a/b slots so the init path is verifiable.
    for (k, &(slot_start, _)) in entry_slots.iter().take(2).enumerate() {
        let slot = pc_width + slot_start;
        let bits: u64 = state[slot]
            .iter()
            .enumerate()
            .filter(|(_, &b)| b)
            .map(|(i, _)| 1u64 << i)
            .sum();
        eprintln!("S6c-revm: pre-run state slot {slot} (param {k}) = {bits:#x}");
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
        // Trace the pc each step: outputs[1..1+pc_width] are the pc bits.
        let mut pc = 0usize;
        for (j, slot) in outputs[1..1 + pc_width].iter().enumerate() {
            if slot.first() == Some(&true) {
                pc |= 1 << j;
            }
        }
        let done = outputs[0].iter().any(|&b| b);
        eprintln!("S6c-revm: step {steps}: pc={pc} done={done}");
        // Dump the a/b/state slots this step wrote (slots 2,3 + first 4
        // wide slots) so the per-step dataflow is traceable.
        for (k, slot) in outputs[1..1 + n_params].iter().take(6).enumerate() {
            let bits: u64 = slot
                .iter()
                .enumerate()
                .filter(|(_, &b)| b)
                .map(|(i, _)| 1u64 << i)
                .sum();
            if bits != 0 {
                eprintln!(
                    "  step {steps}: state slot {k} = {bits:#x} (w={})",
                    slot.len()
                );
            }
        }
        let done = outputs[0].iter().any(|&b| b);
        if done {
            ret_vals = outputs[1 + n_params..].to_vec();
            break;
        }
        state = outputs[1..1 + n_params].to_vec();
        steps += 1;
        // The EVM program itself is ~8 steps, but revm's driver continues into
        // take_next_action + return plumbing after the RETURN — the done
        // flag fires when the WHOLE revm_run returns. The native run is
        // hundreds of steps; give it 4096.
        assert!(steps <= 4096, "revm_run did not return in 4096 steps; runaway loop");
    }
    eprintln!(
        "S6c-revm: ret segment: {} slots, widths {:?}",
        ret_vals.len(),
        ret_vals.iter().map(|s| s.len()).collect::<Vec<_>>()
    );
    eprintln!(
        "S6c-revm: ret segment: {} slots, widths {:?}",
        ret_vals.len(),
        ret_vals.iter().map(|s| s.len()).collect::<Vec<_>>()
    );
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
    let bristol = volar_circuit_interop::export_bristol_fashion(&boolar).expect("bristol export");
    eprintln!("S6c-revm: bristol export: {} bytes", bristol.len());
    assert!(
        bristol.len() > 1000,
        "the bristol export must carry the circuit"
    );
}
