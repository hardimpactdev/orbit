use laravel::db::Transaction;

/// Normalize task ends once, for both row decoding and the Done index. Keep the fraction
/// separate because SQLite rounds timestamps to milliseconds. The first 19 characters
/// contain the local date and whole seconds. A missing zone means UTC.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        // The dot and its consecutive digits. Retain a bare dot so validation can reject it.
        "ALTER TABLE tasks ADD COLUMN ended_fraction TEXT GENERATED ALWAYS AS (
            CASE WHEN substr(ended_at, 20, 1) = '.' THEN
                substr(ended_at, 20, length(ended_at) - 19 -
                    length(ltrim(substr(ended_at, 21), '0123456789')))
            ELSE '' END
        ) VIRTUAL",
        "ALTER TABLE tasks ADD COLUMN ended_zone TEXT GENERATED ALWAYS AS (
            ltrim(substr(ended_at, 20 + length(ended_fraction)), char(9, 10, 11, 12, 13, 32))
        ) VIRTUAL",
        // Round-trip the local date before applying the offset. SQLite otherwise rolls
        // impossible dates into the next month.
        "ALTER TABLE tasks ADD COLUMN ended_utc TEXT GENERATED ALWAYS AS (
            CASE
                WHEN ended_at IS NULL OR instr(ended_at, char(0)) > 0
                    OR upper(substr(ended_at, 1, 19)) NOT GLOB '????-??-??[T ]??:??:??' THEN ''
                WHEN datetime(upper(substr(ended_at, 1, 19)), '+0 seconds')
                    IS NOT replace(upper(substr(ended_at, 1, 19)), 'T', ' ') THEN ''
                WHEN ended_fraction = '.' THEN ''
                WHEN ended_zone NOT IN ('', 'Z', 'z') AND NOT (
                    (ended_zone GLOB '[+-][0-9][0-9]:[0-5][0-9]'
                     OR ended_zone GLOB '[+-][0-9][0-9][0-5][0-9]')
                    AND substr(ended_zone, 2, 2) <= '23'
                ) THEN ''
                ELSE datetime(upper(substr(ended_at, 1, 19)),
                    CASE WHEN ended_zone IN ('', 'Z', 'z') THEN '+0 minutes'
                    ELSE printf('%+d minutes',
                        CASE substr(ended_zone, 1, 1) WHEN '+' THEN -1 ELSE 1 END
                        * (60 * substr(ended_zone, 2, 2) + substr(ended_zone, -2)))
                    END)
            END
        ) VIRTUAL",
        // Keep the first nine digits without rounding, as Chrono does.
        // An offset can move UTC outside the four-digit year range. Such ends, like
        // missing and malformed ones, share the empty key and sort last by ID.
        "ALTER TABLE tasks ADD COLUMN done_key TEXT GENERATED ALWAYS AS (
            CASE WHEN length(ended_utc) = 19 THEN
                ended_utc || '.' || substr(substr(ended_fraction, 2) || '000000000', 1, 9)
            ELSE '' END
        ) VIRTUAL NOT NULL",
        "CREATE INDEX tasks_done ON tasks (done_key, id) WHERE parent_id IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
