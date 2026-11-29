//! Streamed VAFFLE→IR lowering: differential coverage.
//!
//! Property S1: a module lowered through `StreamedLowerer` (bodies fed one
//! at a time, in a scrambled order that includes caller-before-callee)
//! evaluates IDENTICALLY to the VAFFLE interpreter. Since property J
//! already pins the whole-module lowering to the VAFFLE interpreter, this
//! transitively pins streamed == whole-module.
//!
//! Property S2: streamed lowering never panics (mirror of property J's
//! no-panic variant).

use proptest::prelude::*;
use volar_lir::circuits::PACK_W;
use volar_vaffle_target::StreamedLowerer;

use crate::generators::vaffle::gen_vaffle_and_inputs;
use crate::interpreter::ir::eval_ir;
use crate::interpreter::vaffle::eval_vaffle;

/// The evaluator's packed-input convention (property J's): block 0 of the
/// lowered IR is the module trampoline, whose params are `n_param_words`
/// `PACK_W`-wide packed words holding the entry's params concatenated.
fn packed_inputs(inputs: &[Vec<bool>]) -> Vec<Vec<bool>> {
    let flat: Vec<bool> = inputs.iter().flatten().copied().collect();
    (0..flat.len().div_ceil(PACK_W))
        .map(|w| {
            let mut word = flat[w * PACK_W..(w * PACK_W + PACK_W).min(flat.len())].to_vec();
            word.resize(PACK_W, false);
            word
        })
        .collect()
}

/// Run the streamed lowering over `module` (bodies fed in REVERSE index
/// order — the entry lowers last, the exact opposite of the whole-module
/// path's lowering order — so caller-before-callee edges pend and resolve
/// at finish).
fn streamed_lower(
    module: &mut vaffle::Module,
) -> (volar_ir::ir::IRBlocks, volar_ir::ir::IRTypes) {
    // Snapshot the body/import flags BEFORE the lowerer's &mut borrow.
    let is_body: Vec<bool> = module
        .funcs
        .iter()
        .map(|f| matches!(f, vaffle::FuncDecl::Body(_)))
        .collect();
    let entry_fi = is_body
        .iter()
        .position(|&b| b)
        .unwrap_or(0);
    let n_funcs = module.funcs.len();
    // sp_step: module-uniform, generous (the whole-module path computes it
    // from the max value count; 1<<24 covers any generated function's
    // SSA'd value count with headroom).
    let sp_step: u128 = 1 << 24;
    let mut lowerer = StreamedLowerer::new_with_control_provenance(module, entry_fi, sp_step, ());
    for fi in 0..n_funcs {
        if is_body[fi] {
            lowerer.register_body(fi);
        } else {
            lowerer.register_import(fi);
        }
    }
    lowerer.emit_scaffold();
    for fi in (0..n_funcs).rev() {
        if is_body[fi] {
            lowerer.feed(fi);
        }
    }
    lowerer.finish()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn prop_s1_streamed_lowering_preserves_semantics(
        (module, func_id, inputs) in gen_vaffle_and_inputs(),
    ) {
        let vaffle_out = match eval_vaffle(&module, func_id, &inputs) {
            Some(v) => v,
            None => return Ok(()),
        };
        let flat_vaffle: Vec<bool> = vaffle_out.into_iter().flatten().collect();
        let packed = packed_inputs(inputs.as_slice());

        let (streamed, streamed_types) = {
            let mut m = module;
            streamed_lower(&mut m)
        };
        let streamed_out = match eval_ir(&streamed, &streamed_types, &packed) {
            Some(v) => v,
            None => return Ok(()),
        };
        let flat_streamed: Vec<bool> = streamed_out.into_iter().flatten().collect();
        prop_assert_eq!(flat_streamed, flat_vaffle, "streamed lowering changed semantics");
    }

    #[test]
    fn prop_s2_streamed_lowering_does_not_panic(
        (module, _func_id, _inputs) in gen_vaffle_and_inputs(),
    ) {
        let mut m = module;
        let _ = streamed_lower(&mut m);
    }
}
