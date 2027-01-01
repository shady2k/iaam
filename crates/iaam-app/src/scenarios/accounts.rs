//! Atomic account creation with decision history and request idempotency
//! receipts (ADR 0042 points 1 and 4).
//!
//! Account creation has no natural key when no external identity is supplied.
//! Each single or batch call runs in one `Store::transact` together with its
//! `decision_history` rows and, when the caller sends `Idempotency-Key`, its
//! stored response receipt. A retry with the same key and canonical body
//! returns the stored response without writing again; reusing the key with a
//! different body is refused with `AppError::IdempotencyKeyReused`.

use std::collections::BTreeSet;

use iaam_core::ids::{AccountId, PrincipalId};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{
    AccountCreated, AccountDetailView, DecisionEntry, Principal, RequestReceipt, StoreTx, TxResult,
};
use crate::scenarios::documents::hex_hash;

pub const CREATE_ACCOUNT_ROUTE: &str = "POST /v1/accounts";
pub const CREATE_ACCOUNTS_BATCH_ROUTE: &str = "POST /v1/accounts/batch";
pub const CREATE_ACCOUNT_DECISION_OPERATION: &str = "create_account";
pub const CREATE_ACCOUNT_DECISION_UNDO: &str =
    "retire the account; an account carrying no facts is inert";

/// Optional `Idempotency-Key` header paired with the SHA-256 hex digest of the
/// canonical request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRequest {
    pub key: String,
    pub request_hash: String,
}

impl IdempotencyRequest {
    #[must_use]
    pub fn from_canonical_json(key: String, canonical_json: &[u8]) -> Self {
        Self {
            key,
            request_hash: hex_hash(canonical_json).as_str().to_owned(),
        }
    }
}

/// Outcome of creating one account, with its retraction flag read inside the
/// same transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedAccountOutcome {
    pub created: AccountCreated,
    pub retracted: bool,
}

/// One element submitted to `POST /v1/accounts/batch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchAccountInput<R> {
    Valid(AccountDetailView),
    Rejected(R),
}

/// Per-element outcome from `POST /v1/accounts/batch`, preserving the
/// one-based row number and retraction flag read inside the same transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchAccountOutcome<R> {
    Accepted {
        row: usize,
        created: AccountCreated,
        retracted: bool,
    },
    Rejected {
        row: usize,
        rejection: R,
    },
}

/// Result of an idempotent write scenario: either freshly executed or replayed
/// verbatim from `request_receipts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotentResponse<T> {
    Executed(T),
    Replayed { status: u16, body: String },
}

/// Create one account, its `decision_history` row (only when newly created),
/// and its optional request receipt in one transaction.
pub async fn create_account<F>(
    services: &AppServices,
    principal: &Principal,
    account: AccountDetailView,
    idempotency: Option<IdempotencyRequest>,
    encode_receipt: F,
) -> Result<IdempotentResponse<CreatedAccountOutcome>, AppError>
where
    F: FnOnce(&CreatedAccountOutcome) -> Result<(u16, String), AppError> + Send + 'static,
{
    let owner = principal.owner;
    let token_id = principal.token_id;
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            if let Some(replayed) =
                check_receipt(tx, owner, CREATE_ACCOUNT_ROUTE, idempotency.as_ref())?
            {
                return Ok(
                    Box::new(IdempotentResponse::<CreatedAccountOutcome>::Replayed {
                        status: replayed.response_status,
                        body: replayed.response_body,
                    }) as TxResult,
                );
            }
            let created = create_and_record_decision(tx, owner, token_id, account)?;
            let retracted = tx
                .list_account_retractions(owner)?
                .contains(&created.account().id);
            let outcome = CreatedAccountOutcome { created, retracted };
            if let Some(idempotency) = idempotency {
                let (response_status, response_body) = encode_receipt(&outcome)?;
                tx.record_request_receipt(
                    owner,
                    CREATE_ACCOUNT_ROUTE,
                    &idempotency.key,
                    &RequestReceipt {
                        request_hash: idempotency.request_hash,
                        response_status,
                        response_body,
                    },
                )?;
            }
            Ok(Box::new(IdempotentResponse::Executed(outcome)) as TxResult)
        }))
        .await?;
    downcast_response(result, "account creation returned an unexpected result")
}

/// Create a batch of accounts, their `decision_history` rows (only for rows
/// that minted an account), and the optional request receipt in one transaction.
///
/// Validation rejections stay per-element in the result; any store failure
/// rolls back the entire batch and stores no receipt.
pub async fn create_accounts_batch<R, F>(
    services: &AppServices,
    principal: &Principal,
    inputs: Vec<BatchAccountInput<R>>,
    idempotency: Option<IdempotencyRequest>,
    encode_receipt: F,
) -> Result<IdempotentResponse<Vec<BatchAccountOutcome<R>>>, AppError>
where
    R: Send + 'static,
    F: FnOnce(&[BatchAccountOutcome<R>]) -> Result<(u16, String), AppError> + Send + 'static,
{
    let owner = principal.owner;
    let token_id = principal.token_id;
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            if let Some(replayed) =
                check_receipt(tx, owner, CREATE_ACCOUNTS_BATCH_ROUTE, idempotency.as_ref())?
            {
                return Ok(Box::new(
                    IdempotentResponse::<Vec<BatchAccountOutcome<R>>>::Replayed {
                        status: replayed.response_status,
                        body: replayed.response_body,
                    },
                ) as TxResult);
            }
            let retracted: BTreeSet<AccountId> =
                tx.list_account_retractions(owner)?.into_iter().collect();
            let mut outcomes = Vec::with_capacity(inputs.len());
            for (index, input) in inputs.into_iter().enumerate() {
                let row = index + 1;
                match input {
                    BatchAccountInput::Rejected(rejection) => {
                        outcomes.push(BatchAccountOutcome::Rejected { row, rejection });
                    }
                    BatchAccountInput::Valid(account) => {
                        let created = create_and_record_decision(tx, owner, token_id, account)?;
                        let is_retracted = retracted.contains(&created.account().id);
                        outcomes.push(BatchAccountOutcome::Accepted {
                            row,
                            created,
                            retracted: is_retracted,
                        });
                    }
                }
            }
            if let Some(idempotency) = idempotency {
                let (response_status, response_body) = encode_receipt(&outcomes)?;
                tx.record_request_receipt(
                    owner,
                    CREATE_ACCOUNTS_BATCH_ROUTE,
                    &idempotency.key,
                    &RequestReceipt {
                        request_hash: idempotency.request_hash,
                        response_status,
                        response_body,
                    },
                )?;
            }
            Ok(Box::new(IdempotentResponse::Executed(outcomes)) as TxResult)
        }))
        .await?;
    downcast_response(
        result,
        "account batch creation returned an unexpected result",
    )
}

pub(crate) fn check_receipt(
    tx: &mut dyn StoreTx,
    owner: iaam_core::ids::OwnerId,
    route: &str,
    idempotency: Option<&IdempotencyRequest>,
) -> Result<Option<RequestReceipt>, AppError> {
    let Some(idempotency) = idempotency else {
        return Ok(None);
    };
    let Some(stored) = tx.request_receipt(owner, route, &idempotency.key)? else {
        return Ok(None);
    };
    if stored.request_hash != idempotency.request_hash {
        return Err(AppError::IdempotencyKeyReused {
            route: route.to_owned(),
        });
    }
    Ok(Some(stored))
}

fn create_and_record_decision(
    tx: &mut dyn StoreTx,
    owner: iaam_core::ids::OwnerId,
    token_id: uuid::Uuid,
    account: AccountDetailView,
) -> Result<AccountCreated, AppError> {
    let created = tx.create_account(owner, account)?;
    if let AccountCreated::Created(ref stored) = created {
        tx.record_decision(DecisionEntry {
            owner,
            declared_by: Some(PrincipalId(token_id)),
            operation: CREATE_ACCOUNT_DECISION_OPERATION.to_owned(),
            subject: stored.id.inner().to_string(),
            decision: serde_json::json!({ "account": stored.id.inner() }),
            undo: CREATE_ACCOUNT_DECISION_UNDO.to_owned(),
        })?;
    }
    Ok(created)
}

pub(crate) fn downcast_response<T: 'static>(
    result: TxResult,
    unexpected: &'static str,
) -> Result<IdempotentResponse<T>, AppError> {
    result
        .downcast::<IdempotentResponse<T>>()
        .map(|response| *response)
        .map_err(|_| AppError::Store(unexpected.to_owned()))
}
