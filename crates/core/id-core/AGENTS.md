# ID primitives

This crate owns ID minting, parsing, and the `define_id!` macro. Define concrete entity types in the [ids crate](../ids/AGENTS.md).

- Keep generated IDs in the existing `{prefix}_{ulid}` format with a lowercase 26-character ULID suffix. Review compatibility with stored IDs and callers before changing generation, accepted input, or parse errors.
- The current parser checks the exact prefix, separator, and a 26-character ASCII alphanumeric suffix. Changes to those checks can affect IDs already accepted by callers.
- Preserve the generated newtypes' transparent Serde and SQLx representations. The invoking crate provides `serde` and `sqlx`. Use `$crate` for helpers owned by `id_core`.
- Keep `FromStr` as the validating path and `from_trusted` as the wrapper for already validated or internally generated values. Serde deserialization and SQLx decoding provide the transparent representation without invoking `FromStr`.
- Exercise macro changes in both crates with `cargo test --locked -p id_core -p ids`. Cover generation, parsing, and representation when they are affected.
