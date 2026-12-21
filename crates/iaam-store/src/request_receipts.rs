//! Request idempotency receipts for write routes without a natural key
//! (ADR 0042 point 4).
//!
//! A receipt records the canonical request body hash together with the first
//! HTTP status and JSON response body, written in the same transaction as the
//! state change it answers. Retrying the same key and body returns the stored
//! response without writing again; reusing the key with a different body is
//! refused by the caller. Refused requests store no receipt.

use iaam_core::ids::OwnerId;
use rusqlite::{OptionalExtension, params};

use crate::{SqliteStore, StoreError};

/// Stored outcome for one `(owner, route, idempotency_key)` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestReceipt {
    pub request_hash: String,
    pub response_status: u16,
    pub response_body: String,
}

impl SqliteStore {
    /// Read a previously stored receipt for `(owner, route, idempotency_key)`.
    pub fn request_receipt(
        &self,
        owner: OwnerId,
        route: &str,
        idempotency_key: &str,
    ) -> Result<Option<RequestReceipt>, StoreError> {
        let row: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT request_hash, response_status, response_body
                 FROM request_receipts
                 WHERE owner = ?1 AND route = ?2 AND idempotency_key = ?3",
                params![owner.inner().to_string(), route, idempotency_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        row.map(|(request_hash, status, response_body)| {
            let response_status = u16::try_from(status).map_err(|_| StoreError::InvalidValue {
                field: "request_receipts.response_status",
                value: status.to_string(),
            })?;
            Ok(RequestReceipt {
                request_hash,
                response_status,
                response_body,
            })
        })
        .transpose()
    }

    /// Record a request receipt inside the caller's transaction.
    ///
    /// Runs only inside `with_immediate_transaction`: outside one, the receipt
    /// would commit separately from the write it answers (ADR 0042 point 4).
    pub fn record_request_receipt_within(
        &mut self,
        owner: OwnerId,
        route: &str,
        idempotency_key: &str,
        receipt: &RequestReceipt,
    ) -> Result<(), StoreError> {
        self.require_transaction("record_request_receipt_within")?;
        self.conn.execute(
            "INSERT INTO request_receipts
                 (owner, route, idempotency_key, request_hash, response_status, response_body, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                owner.inner().to_string(),
                route,
                idempotency_key,
                receipt.request_hash,
                i64::from(receipt.response_status),
                receipt.response_body,
                crate::now(),
            ],
        )?;
        #[cfg(any(test, feature = "test-support"))]
        crate::fault::write_completed();
        Ok(())
    }
}
