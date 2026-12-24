<!-- Gap ledger for this repo: the source of truth for its open gaps. -->
# orbital-ffi — open gaps

Every open gap this repo owns lives here. This file is the source of truth; the monorepo's `docs/Almadar_Gaps.md` only rolls it up.

- **One entry per gap:** `- **<code>** — <what is wrong and where>. <owning package> [mechanical|architectural] — <evidence, prevention rung>`.
- **Codes:** new gaps use this repo's prefix `G-ORBITAL-FFI-`. Take the "Next code" below, then bump it in the same edit. Codes are never reused or renamed.
- **Close by deleting.** Remove the entry in the same commit as the fix.

Next code: `G-ORBITAL-FFI-003`

- **G-ORBITAL-FFI-002** — The C ABI and JNI doors lose or blur a failure, or take a value nobody gave. orbital-ffi [mechanical] — Occurrences, by reading (2026-12-24), in `src/`: `kernel_c_api.rs:55-58` `orbital_program_held` answers 0 for a null or non-hex digest, the same as "not held"; `kernel_c_api.rs:232-235` holds the program before `ClientPort::new` admits it and `destroy` (:291-297) releases nothing, so `held` answers 1 for a refused program (whether a device keeps programs after destroy is not decided); `kernel_c_api.rs:93`, `:247`, `:251` one process-wide `INIT_ERROR`, so a concurrent init overwrites or clears another's reason; `kernel_c_api.rs:340`, `:535` messages and row references are parsed with serde_json's default depth limit, the schema and host-ask doors use the deep parser; `jni_kernel_bridge.rs:150`, `:235` a negative `now_ms` or `since` becomes 0 (`since` 0 asks for a full snapshot); `kernel_c_api.rs:386-389` `orbital_kernel_take` drains the outbox before serializing, so a serialization failure loses the drained outputs. Reproduction: call each door with that input. Prevention rung: (1) return types that keep absent, refused and failed apart, with a test per door in this crate.
  Pillar: 3. Severity: medium.
  Root cause: OK2.
  Evidence: finding.
  Validate-preventable: no.

