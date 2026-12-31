-- pg_turbovec upgrade 2.18.0 -> 2.19.0
-- Run automatically by `ALTER EXTENSION pg_turbovec UPDATE TO '2.19.0';`.

-- An older library would read the range conditions added below as equality and
-- return too few rows.  It does not have this handler, so a server that has it
-- preloaded refuses this update, and a session that has it loaded gets an
-- error from its next query of a turbovec index.
CREATE OR REPLACE FUNCTION turbovec_index_handler(internal) RETURNS index_am_handler
    AS 'MODULE_PATHNAME', 'turbovec_index_handler_v2_19'
    LANGUAGE c;
-- Locks every turbovec index, so this waits for the transactions that use one.
CREATE FUNCTION forget_index_handler(oid) RETURNS void
    AS 'MODULE_PATHNAME', 'turbovec_forget_index_handler'
    LANGUAGE c STRICT;
SELECT forget_index_handler(c.oid)
  FROM pg_catalog.pg_class c JOIN pg_catalog.pg_am a ON a.oid = c.relam
 WHERE a.amname = 'turbovec'
 ORDER BY c.oid;  -- as the planner locks them
DROP FUNCTION forget_index_handler(oid);

-- Filter column: range conditions, and the timestamp types.
ALTER OPERATOR FAMILY filter_integer_ops USING turbovec ADD
    OPERATOR 2 < (int2, int2),
    OPERATOR 2 < (int2, int4),
    OPERATOR 2 < (int2, int8),
    OPERATOR 2 < (int4, int2),
    OPERATOR 2 < (int4, int4),
    OPERATOR 2 < (int4, int8),
    OPERATOR 2 < (int8, int2),
    OPERATOR 2 < (int8, int4),
    OPERATOR 2 < (int8, int8),
    OPERATOR 3 <= (int2, int2),
    OPERATOR 3 <= (int2, int4),
    OPERATOR 3 <= (int2, int8),
    OPERATOR 3 <= (int4, int2),
    OPERATOR 3 <= (int4, int4),
    OPERATOR 3 <= (int4, int8),
    OPERATOR 3 <= (int8, int2),
    OPERATOR 3 <= (int8, int4),
    OPERATOR 3 <= (int8, int8),
    OPERATOR 4 >= (int2, int2),
    OPERATOR 4 >= (int2, int4),
    OPERATOR 4 >= (int2, int8),
    OPERATOR 4 >= (int4, int2),
    OPERATOR 4 >= (int4, int4),
    OPERATOR 4 >= (int4, int8),
    OPERATOR 4 >= (int8, int2),
    OPERATOR 4 >= (int8, int4),
    OPERATOR 4 >= (int8, int8),
    OPERATOR 5 > (int2, int2),
    OPERATOR 5 > (int2, int4),
    OPERATOR 5 > (int2, int8),
    OPERATOR 5 > (int4, int2),
    OPERATOR 5 > (int4, int4),
    OPERATOR 5 > (int4, int8),
    OPERATOR 5 > (int8, int2),
    OPERATOR 5 > (int8, int4),
    OPERATOR 5 > (int8, int8);
ALTER OPERATOR FAMILY filter_text_ops USING turbovec ADD
    OPERATOR 2 < (text, text),
    OPERATOR 3 <= (text, text),
    OPERATOR 4 >= (text, text),
    OPERATOR 5 > (text, text);
ALTER OPERATOR FAMILY filter_uuid_ops USING turbovec ADD
    OPERATOR 2 < (uuid, uuid),
    OPERATOR 3 <= (uuid, uuid),
    OPERATOR 4 >= (uuid, uuid),
    OPERATOR 5 > (uuid, uuid);
ALTER OPERATOR FAMILY filter_bool_ops USING turbovec ADD
    OPERATOR 2 < (bool, bool),
    OPERATOR 3 <= (bool, bool),
    OPERATOR 4 >= (bool, bool),
    OPERATOR 5 > (bool, bool);
ALTER OPERATOR FAMILY filter_date_ops USING turbovec ADD
    OPERATOR 2 < (date, date),
    OPERATOR 3 <= (date, date),
    OPERATOR 4 >= (date, date),
    OPERATOR 5 > (date, date);
CREATE OPERATOR CLASS filter_timestamptz_ops
    DEFAULT FOR TYPE timestamptz USING turbovec AS
        OPERATOR 1 = (timestamptz, timestamptz),
        OPERATOR 2 < (timestamptz, timestamptz),
        OPERATOR 3 <= (timestamptz, timestamptz),
        OPERATOR 4 >= (timestamptz, timestamptz),
        OPERATOR 5 > (timestamptz, timestamptz),
        FUNCTION 1 timestamptz_cmp(timestamptz, timestamptz);
CREATE OPERATOR CLASS filter_timestamp_ops
    DEFAULT FOR TYPE timestamp USING turbovec AS
        OPERATOR 1 = (timestamp, timestamp),
        OPERATOR 2 < (timestamp, timestamp),
        OPERATOR 3 <= (timestamp, timestamp),
        OPERATOR 4 >= (timestamp, timestamp),
        OPERATOR 5 > (timestamp, timestamp),
        FUNCTION 1 timestamp_cmp(timestamp, timestamp);
