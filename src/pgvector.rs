//! Indexing pgvector's own `vector` columns.
//!
//! pgvector may be installed after this extension, or not at all, so the
//! operator classes over its type cannot be part of our install script.
//! [`enable_pgvector`] creates them on request.

use pgrx::prelude::*;
use pgrx::spi::quote_identifier;

/// `turbovec.enable_pgvector()`: let `USING turbovec` index a column of
/// pgvector's `vector` type.  Needs superuser, as CREATE OPERATOR CLASS does.
/// Creates only what is missing, so it can run again.
///
/// The operator classes have pgvector's names and live in its schema, so they
/// are found wherever its own are.  They do not become members of this
/// extension: pg_dump would then leave them out, and a restore creates
/// `pg_turbovec` before `vector`.
#[pg_extern]
fn enable_pgvector() {
    let schema: Option<String> = Spi::get_one(
        "SELECT (SELECT n.nspname::pg_catalog.text FROM pg_catalog.pg_extension e
                   JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) e.extnamespace
                  WHERE e.extname OPERATOR(pg_catalog.=) 'vector')",
    )
    .unwrap_or_else(|e| error!("turbovec: cannot look up pgvector: {e}"));
    let Some(schema) = schema else {
        crate::report_with_hint(
            PgLogLevel::ERROR,
            PgSqlErrorCode::ERRCODE_UNDEFINED_OBJECT,
            "pgvector is not installed in this database",
            "Run CREATE EXTENSION vector first.",
        );
        return;
    };
    let quoted_schema = quote_identifier(&schema);
    let vector = format!("{quoted_schema}.vector");
    for (name, operator) in [
        ("vector_cosine_ops", "<=>"),
        ("vector_ip_ops", "<#>"),
        ("vector_l2_ops", "<->"),
        ("vector_l1_ops", "<+>"),
    ] {
        let operator = format!("{quoted_schema}.{operator}");
        // pgvector has had <+> since 0.7.0.  Before that, one in its schema is
        // somebody else's.
        let wanted: Option<bool> = Spi::get_one_with_args(
            "SELECT EXISTS (
                SELECT FROM pg_catalog.pg_depend d
                 WHERE d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_operator'::pg_catalog.regclass
                   AND d.objid OPERATOR(pg_catalog.=) pg_catalog.to_regoperator($1)::pg_catalog.oid
                   AND d.deptype OPERATOR(pg_catalog.=) 'e'
             ) AND NOT EXISTS (
                SELECT FROM pg_catalog.pg_opclass c
                  JOIN pg_catalog.pg_am a ON a.oid OPERATOR(pg_catalog.=) c.opcmethod
                  JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.opcnamespace
                 WHERE a.amname OPERATOR(pg_catalog.=) 'turbovec'
                   AND n.nspname OPERATOR(pg_catalog.=) $2::pg_catalog.name
                   AND c.opcname OPERATOR(pg_catalog.=) $3::pg_catalog.name)",
            &[
                format!("{operator}({vector},{vector})").into(),
                schema.as_str().into(),
                name.into(),
            ],
        )
        .unwrap_or_else(|e| error!("turbovec: cannot look up operator class {name}: {e}"));
        if wanted == Some(true) {
            Spi::run(&format!(
                "CREATE OPERATOR CLASS {quoted_schema}.{name} FOR TYPE {vector} USING turbovec AS
                 OPERATOR 1 {operator} ({vector}, {vector}) FOR ORDER BY pg_catalog.float_ops"
            ))
            .unwrap_or_else(|e| error!("turbovec: cannot create operator class {name}: {e}"));
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    // The rest needs pgvector: tests/e2e/22_pgvector_column.sh.
    #[pg_test(error = "pgvector is not installed in this database")]
    fn enable_pgvector_without_pgvector() {
        Spi::run("SELECT turbovec.enable_pgvector()").unwrap();
    }
}
