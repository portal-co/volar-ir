//! Movfuscation over streamed lowering: differential coverage.
//!
//! Property M1: movfuscating the streamed lowering of a module produces a
//! byte-identical step circuit to movfuscating the whole-module lowering
//! of the same module. Since property J pins the whole-module lowering to
//! the VAFFLE interpreter and property S1 pins the streamed lowering to
//! it too, this pins the movfuscated step circuit against both — the
//! streamed pipeline (staged import → fold → feed → movfuscate) lands on
//! exactly the circuit the batch pipeline would have produced.
//!
//! Property M2: movfuscating the streamed lowering never panics (mirror).

use proptest::prelude::*;
use volar_ir_passes::movfuscate::movfuscate_ir_with_control_provenance;

use crate::generators::vaffle::gen_vaffle_and_inputs;
use crate::properties::streamed_lower::streamed_lower;
use volar_vaffle_target::lower_vaffle_to_ir_with_control_provenance;

/// Whole-module incremental lowering with explicit control provenance
/// (the batch path's shape). The provenance path is required because a
/// generated module may have a statement-free entry function, whose
/// trampoline infrastructure needs an explicit provenance source.
fn whole_module_lower(module: &vaffle::Module) -> (volar_ir::ir::IRBlocks, volar_ir::ir::IRTypes) {
    lower_vaffle_to_ir_with_control_provenance(module, &())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_m1_movfuscate_streamed_matches_whole_module(
        (mut module, _func_id, _inputs) in gen_vaffle_and_inputs(),
    ) {
        // vaffle::Module is NOT Clone; the generator yields one Module per
        // case, so run the whole-module path first (borrowing), then the
        // streamed path (needs &mut). Neither lowering mutates the module
        // in a way the other reads — both are self-contained lowerings of
        // the same source, just with different module-borrow patterns.
        let (whole, mut whole_types) = whole_module_lower(&module);
        let (streamed, mut streamed_types) = streamed_lower(&mut module);
        // Explicit control provenance: streamed modules may carry a
        // statement-free entry (the trampoline's provenance source), and
        // movfuscate's infrastructure statements need a source.
        let streamed_mf =
            movfuscate_ir_with_control_provenance(&streamed, &mut streamed_types, &());
        let whole_mf = movfuscate_ir_with_control_provenance(&whole, &mut whole_types, &());
        prop_assert_eq!(
            format!("{streamed_mf:?}"),
            format!("{whole_mf:?}"),
            "movfuscate(streamed lowering) != movfuscate(whole-module lowering)"
        );
    }

    #[test]
    fn prop_m2_movfuscate_streamed_does_not_panic(
        (mut module, _func_id, _inputs) in gen_vaffle_and_inputs(),
    ) {
        let (streamed, mut streamed_types) = streamed_lower(&mut module);
        let _ = movfuscate_ir_with_control_provenance(&streamed, &mut streamed_types, &());
    }
}
