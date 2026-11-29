# Streaming (event-based) import — deferred design

Status: **deferred**, not scheduled. Staged multi-bitcode import
(`ImportSession`, landed in `f30765e`/`a23dcb8`) is the first-line fix for
the import-phase RSS wall. Streaming is the fallback if staged imports
still exceed the RAM gate on the revm → Steel port.

## When to reach for this

Build it only if a staged run of the revm wasm32 pipeline still exceeds
the RAM gate **during import** (measured 2026-11-28: single-pass import
peaks ~14 GB even with byte cells; staged import with per-stage lowering
and drops is expected to bring this under the 12 GiB gate — measure
first).

## The design (as sketched, to be refined when picked up)

Today the importer materializes the whole `vaffle::Module` (all functions'
bodies, all values) before `lower_vaffle_to_ir` runs. For revm that is
~15.3M values resident at once, plus the lowering's own transients.

Streaming replaces the materialized module with a pipeline of events:

1. **Importer emits function-level events instead of accumulating
   `funcs`**: `FunctionBegin { name, sig }`, `BlockBegin { id, params }`,
   `Value(id, kind)`, `BlockEnd { terminator }`, `FunctionEnd`. The
   `FuncId`-reservation protocol (`func_id` reserves a placeholder before
   the body is walked) already gives stable forward references — events
   just stream the body instead of storing it.

2. **VAFFLE lowering becomes a streaming pass**: `lower_vaffle_to_ir`
   today takes `&Module` and produces `IRBlocks`. The streaming variant
   consumes `FunctionEvent`s and emits block-level events
   (`IRBlockComplete`), maintaining only per-function transient state
   (the SSA rename maps, sp slots). Cross-function state (call-graph
   signature table) is already separate (`sig_of`).

3. **Patching function-entry blocks as they appear**: today the
   movfuscator/lowering plans all blocks up front because call targets
   must exist before calls reference them. In streaming form, a `Call`
   event referencing a not-yet-seen function emits a **patch site** (the
   call's target field in the emitted IR block); when the callee's
   `FunctionBegin` arrives, the patch table resolves it. This replaces
   "plan all at once" with "patch in newly-found entry blocks as they
   come up" — the same two-phase shape the existing `func_id`
   placeholder mechanism already uses inside one function.

4. **Memory shape**: peak RSS becomes (one function's IR) + (patch
   table) + (accumulated output, which the consumer — movfuscate's
   drain — can consume incrementally in Release mode). The module-wide
   15.3M-value spike disappears.

## Why deferred

- Staged import already breaks the single module into per-bitcode
  pieces; whether that is enough is measurable cheaply (one guarded run)
  versus building the streaming pipeline (a rewrite of the lowering's
  contract, plus patch-table plumbing in the movfuscator).
- The 14 pre-existing word-freeze test failures and the revm pipeline's
  movfuscation-phase behavior are higher-leverage to unblock first.

## Relationship to staged import

Streaming does not replace `ImportSession` — it composes with it: the
session's per-stage drains stay; only the module materialization
(`take_module`) is replaced by the event stream. If staged import fits
under the RAM gate, streaming never needs to exist.
