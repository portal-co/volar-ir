// @reliability: experimental
// @ai: assisted
//! `volar-vaffle-target` — the LIR target and WAFFLE lowering for VAFFLE IR.
//!
//! Exports:
//! - [`VaffleTarget`] / [`VaffleValue`] / [`VaffleBlock`] — a [`LirTarget`]
//!   that builds a VAFFLE [`Module`] using the shared GF(2) bit-circuit
//!   arithmetic from [`volar_lir::circuits`].
//! - [`waffle_lower`] — translation of WAFFLE [`FunctionBody`] to VAFFLE,
//!   covering integer ops, branches, and direct function calls.
//! - [`vc`] — opt-in vc-spec call configuration, memory writes/reveals, and
//!   VCI `reveal_*` lowering onto [`volar_side::SideId`] + typed regions.

#![no_std]
extern crate alloc;

pub mod circuit_helpers;
pub mod import_config;
pub mod lower_to_ir;
#[cfg(feature = "lazy-ir-plan")]
pub mod plan;
pub mod streamed;
pub mod target;
pub mod vaffle_regions;
pub mod vaffle_ssa;
pub mod vc;
pub mod waffle_lower;

pub use circuit_helpers::{
    intern_circuit_helper, width_type, CircuitHelperMode, HelperKey, HelperOp,
};
pub use import_config::{WaffleImportConfig, WaffleImportKind};
pub use lower_to_ir::{
    entry_param_sides, lower_vaffle_to_ir, lower_vaffle_to_ir_fully_inlined,
    lower_vaffle_to_ir_incremental, lower_vaffle_to_ir_owned,
    lower_vaffle_to_ir_with_control_provenance,
    lower_vaffle_to_ir_with_inlining,
};
pub use streamed::StreamedLowerer;
pub use target::{VaffleBlock, VaffleTarget, VaffleValue};
pub use vc::{
    VcArg, VcArtifact, VcConfig, VcMemReveal, VcMemWrite, VcProtection, VcSideHandler,
    VcVisibility,
};
pub use waffle_lower::{
    UnsupportedOp, WasmMetadataMode, lower_waffle_function, lower_waffle_function_lazy,
    lower_waffle_module, lower_waffle_module_with_metadata, lower_waffle_module_with_vc,
};
