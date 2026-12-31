-- pg_turbovec upgrade 2.19.0 -> 2.20.0
-- Run automatically by `ALTER EXTENSION pg_turbovec UPDATE TO '2.20.0';`.

CREATE FUNCTION turbovec."enable_pgvector"() RETURNS void
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'enable_pgvector_wrapper';
