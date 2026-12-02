# PostgreSQL queries

Use this crate for reusable TokenCraft data access. SQL migrations live in [`crates/db/migrations`](../db/migrations) and operational SQL lives in [`deploy/`](../../deploy).

## Queries and types

- Group queries by table or repository domain. Follow nearby layout. Small table modules usually keep one query per file. Keep related request projections and shared filters together when they need to evolve together.
- Prefer compile-checked SQLx macros for fixed SQL where the surrounding code uses them. Reuse parameterized `query_as` or `QueryBuilder` for existing runtime projections and dynamic filters. Bind data values and choose SQL fragments from fixed, reviewed alternatives.
- Select the columns the caller needs. Preserve SQL aliases, nullability, result types, sort order, and cursor semantics. For a compile-checked typed ID column, follow overrides such as `AS "id: ids::UserId"` and `AS "id?: ids::UserId"` for nullable IDs. Use `.as_str()` where the SQL bind expects text.
- Keep simple queries executor-generic when they need to run against either a pool or an open transaction. Leave multi-step transaction ownership with the service coordinating the operation, unless the existing helper owns a deliberate database boundary.
- Return `sqlx::Result` from ordinary query functions and let the caller map errors to domain or HTTP outcomes. Preserve the distinction between a missing row, a zero-row guarded mutation, and a database error.

## Correctness and verification

- Use the existing account, project, and client predicates on both reads and writes. Keep ownership and state checks in the guarded statement or transaction. Preserve applicable foreign keys, constraints, triggers, and partial unique indexes.
- Follow existing admission, claim, lease, and lock ownership rules. Keep transactions short and preserve cancellation behavior. For pagination or worker queue changes, check ordering, limits, index use, and behavior under contention.
- For compile-checked queries, build against a disposable PostgreSQL 17 database with the current migrations. Set `DATABASE_URL` for compilation and `SQLX_OFFLINE=false`, as the [launcher](../bin/tokencraft/src/dev.rs) and [CI](../../.github/workflows/ci.yml) do.
- When tests use [`db::test_fixtures`](../db/src/test_fixtures.rs), set `FOUNDATION_TEST_DATABASE_URL` to a separate disposable database named `*_test` or `foundation_test_*`. Use the scoped query tests with `cargo test --locked -p db_queries` and the relevant gateway smoke check when behavior crosses layers.
