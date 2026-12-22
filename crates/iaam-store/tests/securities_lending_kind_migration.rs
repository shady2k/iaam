//! A dictionary carrying a securities-lending mapping survives the migration
//! that widens its CHECK, and the new kind is accepted afterwards.
use iaam_store::schema::{MIGRATIONS, SCHEMA_VERSION, migrate};
use rusqlite::Connection;

#[test]
fn migration_twenty_seven_preserves_dictionary_rows_and_accepts_lending_income() {
    let conn = Connection::open_in_memory().unwrap();
    for (version, sql) in MIGRATIONS {
        if version <= 26 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "PRAGMA user_version = 26;
         INSERT INTO broker_operation_kinds
             (broker, source_kind, kind, origin, dictionary, recorded_at)
         VALUES
             ('finam', 'INCOME', 'coupon', 'owner', NULL, '2026-01-01T00:00:00Z'),
             ('finam', 'INCOME:Купонный доход', 'coupon', 'contract', 'seed-v1', '2026-01-01T00:00:00Z');",
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO broker_operation_kinds VALUES
                ('finam', 'INCOME:Доход по предоставлениям займа',
                 'securities_lending_income', 'contract', 'seed-v1',
                 '2026-01-01T00:00:00Z')",
            [],
        )
        .is_err()
    );

    migrate(&conn).expect("migrate the widened dictionary");

    let rows: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT source_kind, kind, origin FROM broker_operation_kinds ORDER BY source_kind",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("INCOME".to_owned(), "coupon".to_owned(), "owner".to_owned()),
            (
                "INCOME:Купонный доход".to_owned(),
                "coupon".to_owned(),
                "contract".to_owned()
            ),
        ]
    );
    conn.execute(
        "INSERT INTO broker_operation_kinds VALUES
            ('finam', 'INCOME:Доход по предоставлениям займа',
             'securities_lending_income', 'contract', 'seed-v1',
             '2026-01-01T00:00:00Z')",
        [],
    )
    .expect("lending income mapping accepted");
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}
