//! Streamed VAFFLE→IR lowering: bodies arrive one at a time, IR blocks
//! accumulate into ONE module so cross-function call edges work as
//! intended.
//!
//! The whole-module paths ([`crate::lower_vaffle_to_ir_incremental`]) scan
//! every body up front (Phase-A facts) before any function lowers. This
//! driver drops that requirement: a function's LAYOUT is registered the
//! moment its declaration is known (a declaration-only import, or a body),
//! and the body lowers whenever it arrives — possibly after callers have
//! already lowered (cross-bitcode call graphs).
//!
//! Soundness of caller-before-callee lowering: a caller's emitted code
//! reads only the callee's `callee_layout` — ret words, continuation shape,
//! `n_param_words` — all derived from the SIGNATURE, which the declaration
//! carries. The callee's `own_layout` (its private spill region, sized by
//! its SSA'd value count) affects only the callee's own lowering and the
//! module-uniform `sp_step` headroom. A late-arriving body therefore only
//! UPGRADES its own `func_info` entry; pending call edges resolve at
//! [`StreamedLowerer::finish`], whichever order bodies arrived in.
//!
//! Optimization boundary: callers fold/trim each batch's VAFFLE bodies
//! (e.g. `volar_ir_opt::vaffle::fold_vaffle_module`) BEFORE feeding them —
//! that is the "optimize as they go through" contract. IR-level passes run
//! once at the end, on the merged module.
//!
//! `sp_step` must be MODULE-UNIFORM (SP advances by it at every call site,
//! so frame addressing is only disjoint if it exceeds every function's
//! frame size). The whole-module paths compute it from the resident
//! module's max value count; a streamed caller supplies it up front — use
//! a bound covering the largest function's SSA'd value count (the SSA adds
//! SP-threading params and spill/reloads on top of the raw count), e.g.
//! `1 << 24` covers any single revm-scale function generously.

use vaffle::Module;
use volar_ir::ir::{IRBlocks, IRTypes};

use crate::lower_to_ir::LowerCtx;

/// Streamed driver over a persistent [`LowerCtx`] in dynamic
/// (block-ids-assigned-at-emission) mode.
pub struct StreamedLowerer<'m, P: Clone> {
    ctx: LowerCtx<'m, P>,
    sp_step: u128,
}

impl<'m, P: Clone> StreamedLowerer<'m, P> {
    /// Begin a streamed lowering over `module`. `entry_fi` is the module
    /// entry's function index (the trampoline jumps there; its sig carries
    /// the circuit's return arity). `sp_step` must be module-uniform and
    /// exceed every function's frame size — see the module doc.
    /// `control_prov` is the infrastructure provenance for blocks with no
    /// VAFFLE source statement (the same rule the whole-module
    /// control-provenance path uses).
    pub fn new_with_control_provenance(
        module: &'m mut Module<P>,
        entry_fi: usize,
        sp_step: u128,
        control_prov: P,
    ) -> Self {
        let mut ctx = LowerCtx::new_with_control_provenance(module, control_prov);
        ctx.dyn_alloc = true;
        ctx.stream_set_entry(entry_fi, sp_step);
        Self { ctx, sp_step }
    }

    /// [`Self::new_with_control_provenance`] with the `()` provenance used
    /// by modules whose values carry unit provenance (the common case for
    /// imported/optimized VAFFLE).
    pub fn new(module: &'m mut Module<P>, entry_fi: usize, sp_step: u128) -> Self
    where
        P: Default,
    {
        Self::new_with_control_provenance(module, entry_fi, sp_step, P::default())
    }

    /// Register function `fi`'s layout from a BODY (compute its SSA facts
    /// via a throwaway SSA — the same arithmetic Phase A of the
    /// whole-module path uses, per function at feed time). Idempotent per
    /// function; a re-register with a body upgrades a declaration-only
    /// registration.
    pub fn register_body(&mut self, fi: usize) {
        self.ctx.stream_register_body(fi, self.sp_step);
    }

    /// Register function `fi` as a declaration-only import (sig-derived
    /// layout, no spill region). A later [`Self::register_body`] upgrades
    /// it when the body arrives.
    pub fn register_import(&mut self, fi: usize) {
        self.ctx.stream_register_import(fi);
    }

    /// Emit the module trampoline + exit scaffold. The entry function's
    /// layout must already be registered.
    pub fn emit_scaffold(&mut self) {
        self.ctx.stream_emit_scaffold();
    }

    /// Lower function `fi`'s body into the accumulating block sequence
    /// (SSA-ify, lower, drop — the whole-module path's per-function
    /// sequence, unchanged). Requires a prior registration.
    pub fn feed(&mut self, fi: usize) {
        self.ctx.stream_feed(fi);
    }

    /// Resolve pending call edges, append accumulated continuation blocks,
    /// and finish into the merged IR module.
    pub fn finish(self) -> (IRBlocks<P>, IRTypes) {
        self.ctx.stream_resolve_and_finish()
    }
}
