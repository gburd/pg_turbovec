-- pg_turbovec upgrade 2.17.1 -> 2.17.2
-- Run automatically by `ALTER EXTENSION pg_turbovec UPDATE TO '2.17.2';`.
--
-- No new objects.  This repairs two functions in databases upgraded from an
-- older release, so that they match a fresh install:
--
-- * nearest_partitions() was declared RETURNS SETOF oid by the 2.4.0--2.5.0
--   script, so `SELECT partition FROM turbovec.nearest_partitions(...)`
--   failed with "column "partition" does not exist".
-- * turbovec_dump_id0() was never created by any upgrade script.
--
-- CREATE OR REPLACE keeps views that depend on them, and changes nothing in a
-- database installed fresh.
CREATE OR REPLACE FUNCTION turbovec."nearest_partitions"(
	"parent" oid,
	"query" turbovec.vector,
	"k_partitions" INT,
	"metric" TEXT DEFAULT '<=>'
) RETURNS TABLE (
	"partition" oid
)
STRICT STABLE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'nearest_partitions_wrapper';

CREATE OR REPLACE FUNCTION turbovec."turbovec_dump_id0"(
	"index" oid
) RETURNS TABLE (
	"slot" bigint,
	"id" bigint,
	"prev_id" bigint,
	"next_id" bigint
)
STRICT VOLATILE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'turbovec_dump_id0_wrapper';
