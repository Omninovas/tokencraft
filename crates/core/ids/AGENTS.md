# Entity IDs

This crate defines TokenCraft's concrete ID types with [`define_id!`](../id-core/AGENTS.md). Use these types for entity IDs in domain code and query interfaces.

- Generate a new entity ID with `EntityId::generate()`. Use `.as_str()` or `.into_string()` at string-based storage and protocol boundaries.
- Parse untrusted IDs with `.parse::<EntityId>()` before using them. Transparent deserialization alone does not validate the prefix or suffix. Reserve `from_trusted` for values whose shape and type are established by the producer or storage contract. Apply authorization separately.
- Add a new type to the matching domain group in [`src/lib.rs`](src/lib.rs), for example `define_id!(pub struct WidgetId => "wgt");`. Check nearby types and schema constraints before choosing a prefix. Keep existing prefixes stable for stored rows and API clients.
- If the type needs a doc comment, put the comment on its own line inside a multiline macro invocation so the macro receives the attribute.
- Match the [query crate's typed ID conventions](../../db-queries/AGENTS.md) for binds and column aliases. Run `cargo test --locked -p ids` when changing this crate. The existing tests cover the shared newtype behavior.
