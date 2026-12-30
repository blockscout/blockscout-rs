-- The OP interop finality reader (ADR-025): the confirmed rows of a chain in a
-- block range. IF NOT EXISTS lets ops pre-build it CONCURRENTLY out of band
-- (drop an INVALID leftover first).
CREATE INDEX IF NOT EXISTS idx_op_interop_events_confirmed
    ON op_interop_events (bridge_id, chain_id, block_number)
    WHERE state = 'confirmed';
