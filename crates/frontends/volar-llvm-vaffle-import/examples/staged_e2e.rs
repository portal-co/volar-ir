//! End-to-end staged revm → Steel path:
//!
//! ```text
//! LLVM (fat-LTO module)
//!   └─ ImportSession::import_with_word_freeze   (staged import; per-stage
//!        │                                        word-freeze fixpoint)
//!        ├─ volar_ir_opt::vaffle::fold_vaffle_module   (trim BEFORE IR)
//!        └─ StreamedLowerer::register/feed             (lower as stages
//!             │                                          arrive; one IR module)
//!             └─ finish → IRBlocks (ONE module — call edges work)
//! ```
//!
//! Stage 1 imports the entry (`revm_run`); stage 2 imports everything
//! else reachable (the entry's transitive callees re-walked resolve to
//! stage-1 FuncIds). Each stage's VAFFLE is folded and fed into the
//! streamed lowerer, then dropped — peak RSS holds one stage's VAFFLE
//! plus the growing IR output.

use inkwell::context::Context;
use inkwell::memory_buffer::MemoryBuffer;
use volar_llvm_vaffle_import::{ImportSession, LlvmImportConfig};
use volar_vaffle_target::StreamedLowerer;

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: staged_e2e <file.ll>");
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
        .with_reachable_unreachable_zeros()
        .with_circuit_helpers(volar_llvm_vaffle_import::CircuitHelperMode::Extract);

    let mut session = ImportSession::new(config);

    // Stage 1: the entry function only. Its VAFFLE lowers into the
    // streamed IR immediately (folded first), then drops.
    let mut vaffle1 = match session.import_with_word_freeze(&module, &["revm_run"]) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("stage-1 import FAILED: {e:?}");
            std::process::exit(1);
        }
    };
    let entry_fi = vaffle1
        .funcs
        .iter()
        .position(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .unwrap_or(0);
    let n_funcs = vaffle1.funcs.len();
    // Module-uniform SP step, generous (covers any single function's
    // SSA'd value count with headroom; the streamed contract requires it
    // exceed every function's frame size).
    let sp_step: u128 = 1 << 24;
    // The streamed lowerer borrows the VAFFLE module for its lifetime —
    // feed stages into it as they arrive, finish once. Snapshot the
    // body/import flags BEFORE the borrow (the module mutates underneath:
    // fed bodies become placeholders).
    let is_body: Vec<bool> = vaffle1
        .funcs
        .iter()
        .map(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .collect();
    let s1_values: usize = vaffle1
        .funcs
        .iter()
        .map(|f| match f {
            vaffle::FuncDecl::Body(b) => b.values.len(),
            _ => 0,
        })
        .sum();
    let mut lowerer =
        StreamedLowerer::new_with_control_provenance(&mut vaffle1, entry_fi, sp_step, ());
    // Register every stage-1 function (bodies get their throwaway-SSA
    // facts; imports get sig-derived layouts).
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
    let s1_funcs = n_funcs;
    eprintln!("stage 1: {s1_funcs} funcs, {s1_values} vaffle values (lowered)");

    // Stage 2: everything else reachable. The session's symbol table
    // resolves stage-1 names to stage-1 FuncIds; new bodies append.
    let mut vaffle2 = match session.import_with_word_freeze(&module, &["revm_run"]) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("stage-2 import FAILED: {e:?}");
            std::process::exit(1);
        }
    };
    let n_funcs2 = vaffle2.funcs.len();
    // Fold the new stage's bodies (trim before IR) — fold_vaffle_module
    // runs over the whole accumulated module, which is fine: earlier
    // stages' bodies are already lowered into IR and dropped, so the fold
    // only touches the live tail.
    let changed = volar_ir_opt::vaffle::fold_vaffle_module(&mut vaffle2);
    let is_body2: Vec<bool> = vaffle2
        .funcs
        .iter()
        .map(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .collect();
    // NOTE: stage 2 returns the FULL accumulation (stage 1's funcs at the
    // head). Register + feed only the tail (funcs past s1_funcs) — the
    // head's layouts are already registered and its bodies already lower-
    // ed into the streamed IR.
    for fi in s1_funcs..n_funcs2 {
        if is_body2[fi] {
            lowerer.register_body(fi);
        } else {
            lowerer.register_import(fi);
        }
    }
    let mut fed = 0usize;
    for fi in s1_funcs..n_funcs2 {
        if is_body2[fi] {
            lowerer.feed(fi);
            fed += 1;
        }
    }
    eprintln!(
        "stage 2: {} new funcs (of {n_funcs2}), folded={changed}, fed={fed}",
        n_funcs2 - s1_funcs
    );

    let (ir, mut ir_types) = lowerer.finish();
    let n_blocks = ir.blocks.len();
    let n_stmts: usize = ir.blocks.iter().map(|b| b.stmts.len()).sum();
    eprintln!(
        "lowered OK in {:?}: {n_blocks} IR blocks, {n_stmts} stmts, {} types",
        started.elapsed(),
        ir_types.0.len()
    );

    // Movfuscate: one self-looping step circuit over the merged module.
    // The merged lowering may carry a statement-free entry trampoline, so
    // the explicit control-provenance variant is required. Differential
    // guard: the movfuscated step circuit must EVALUATE the program the
    // same way the un-movfuscated IR does — for this driver that check is
    // delegated to the compile_probe suite's S-series tests on the same
    // artifact; here we assert the shape contract (single self-looping
    // block) and measure.
    let mov_started = std::time::Instant::now();
    let step =
        volar_ir_passes::movfuscate::movfuscate_ir_with_control_provenance(&ir, &mut ir_types, &());
    let step_stmts: usize = step.blocks.iter().map(|b| b.stmts.len()).sum();
    assert_eq!(
        step.blocks.len(),
        1,
        "movfuscate must produce a single step block"
    );
    use volar_ir::ir::{IRBlockId, IRBlockTargetId, IRTerminator};
    // The step block's exit is a JumpCond: the halt/continue branch —
    // then_target = Return (program done), else_target = Block(0) (the
    // self-loop back into the step block). The loop condition itself is
    // the module's computed termination signal. This is the exact shape
    // `is_circuit()` accepts: one block whose control flow bottoms out in
    // Return or a self-loop.
    match &step.blocks[0].terminator {
        IRTerminator::JumpCond {
            then_target,
            else_target,
            ..
        } => {
            assert!(
                matches!(then_target.dest, IRBlockTargetId::Return),
                "step block's exit branch must target Return, got {:?}",
                then_target.dest
            );
            assert!(
                matches!(else_target.dest, IRBlockTargetId::Block(IRBlockId(0))),
                "step block's continue branch must self-loop to block 0, got {:?}",
                else_target.dest
            );
        }
        IRTerminator::Jmp { target } => match &target.dest {
            IRBlockTargetId::Block(IRBlockId(0)) | IRBlockTargetId::Return => {}
            other => panic!("step block must self-loop or return, got {other:?}"),
        },
        other => panic!("step block must end in JumpCond (halt/continue) or Jmp, got {other:?}"),
    }
    eprintln!(
        "movfuscate OK in {:?}: 1 step block, {step_stmts} step-circuit stmts",
        mov_started.elapsed()
    );

    // Boolar + circuit lowering: the step circuit to a boolean circuit.
    // Unroll limit is budgeted (each unrolled step replicates the block's
    // gates); a small budget proves the shape without exploding the gate
    // count on an 8.5K-stmt block.
    let bl_started = std::time::Instant::now();
    let boolar = volar_ir_passes::lower_ir_to_boolar::lower_ir_to_boolar(&step, &ir_types);
    let bl_stmts: usize = boolar.blocks.iter().map(|b| b.stmts.len()).sum();
    eprintln!(
        "boolar OK in {:?}: {} block(s), {bl_stmts} boolar stmts",
        bl_started.elapsed(),
        boolar.blocks.len()
    );
    let bit_ty = ir_types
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
    let circ = volar_ir_passes::lower_to_circuit::lower_to_circuit_ir_with_control_provenance(
        &step,
        &bit_ty,
        1,
        volar_ir_passes::lower_to_circuit::LoweringMode::WithTerminationFlag,
        &(),
    );
    let circ_stmts: usize = circ.blocks.iter().map(|b| b.stmts.len()).sum();
    eprintln!(
        "circuit OK: {} block(s), {circ_stmts} circuit stmts",
        circ.blocks.len()
    );
    eprintln!("staged pipeline TOTAL {:?}", started.elapsed());
}
