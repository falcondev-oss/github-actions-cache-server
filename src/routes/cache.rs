//! Twirp `CacheService` handlers and the metrics endpoint.

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use twirp::{Request, TwirpErrorResponse};

use super::AppState;
use crate::error::Failure;
use crate::http::HttpError;
use crate::metrics::LookupResult;
use crate::scope::{AuthError, CacheScope};
use crate::storage::{CacheQuery, CreatedUpload, EntryIdentity};
use crate::twirp::{
    CreateCacheEntryRequest, CreateCacheEntryResponse, FinalizeCacheEntryUploadRequest,
    FinalizeCacheEntryUploadResponse, GetCacheEntryDownloadUrlRequest,
    GetCacheEntryDownloadUrlResponse,
};

impl From<AuthError> for TwirpErrorResponse {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Unauthorized(reason) => twirp::unauthenticated(reason),
            AuthError::KeysUnavailable => twirp::unavailable(error.to_string()),
        }
    }
}

impl From<Failure> for TwirpErrorResponse {
    fn from(failure: Failure) -> Self {
        tracing::error!(error = %failure, "request failed");
        twirp::internal("Internal Server Error")
    }
}

/// The identity a save writes under: the token's first writable scope.
fn save_identity(scope: &CacheScope, key: String, version: String) -> twirp::Result<EntryIdentity> {
    let write_scope = scope
        .write_scope()
        .ok_or_else(|| twirp::permission_denied("No scope with write permission found"))?;
    Ok(EntryIdentity {
        key: non_empty(key)?,
        version: non_empty(version)?,
        scope: write_scope.scope.clone(),
        repo_id: scope.repo_id.clone(),
    })
}

/// Rejects the empty `key` or `version` an omitted field decodes to.
fn non_empty(field: String) -> twirp::Result<String> {
    if field.is_empty() {
        return Err(twirp::invalid_argument(
            "key and version must be non-empty strings",
        ));
    }
    Ok(field)
}

#[twirp::async_trait::async_trait]
impl crate::twirp::CacheService for AppState {
    async fn create_cache_entry(
        &self,
        req: Request<CreateCacheEntryRequest>,
    ) -> twirp::Result<twirp::Response<CreateCacheEntryResponse>> {
        let scope = self.verifier.cache_scope(req.headers()).await?;
        let CreateCacheEntryRequest { key, version } = req.into_body();
        let identity = save_identity(&scope, key, version)?;
        match self.storage.create_upload(&identity).await? {
            CreatedUpload::Created { upload, capability } => {
                Ok(twirp::Response::new(CreateCacheEntryResponse {
                    ok: true,
                    // The capability is base64url, so it needs no escaping.
                    signed_upload_url: format!(
                        "{}/devstoreaccount1/upload/{}?sig={capability}",
                        self.config.api_base_url, upload.id
                    ),
                    message: String::new(),
                }))
            }
            // GitHub answers a duplicate reservation with 409, not 200 with ok: false.
            CreatedUpload::AlreadyExists => Err(twirp::already_exists(
                "cache entry with the same key, version, and scope already exists",
            )),
        }
    }

    async fn finalize_cache_entry_upload(
        &self,
        req: Request<FinalizeCacheEntryUploadRequest>,
    ) -> twirp::Result<twirp::Response<FinalizeCacheEntryUploadResponse>> {
        let scope = self.verifier.cache_scope(req.headers()).await?;
        let FinalizeCacheEntryUploadRequest {
            key,
            size_bytes,
            version,
        } = req.into_body();
        let identity = save_identity(&scope, key, version)?;
        let upload = self
            .storage
            .complete_upload(&identity, size_bytes)
            .await?
            .ok_or_else(|| twirp::not_found("Upload not found"))?;
        self.metrics.record_upload();
        Ok(twirp::Response::new(FinalizeCacheEntryUploadResponse {
            ok: true,
            entry_id: upload.id,
            message: String::new(),
        }))
    }

    async fn get_cache_entry_download_url(
        &self,
        req: Request<GetCacheEntryDownloadUrlRequest>,
    ) -> twirp::Result<twirp::Response<GetCacheEntryDownloadUrlResponse>> {
        let scope = self.verifier.cache_scope(req.headers()).await?;
        let GetCacheEntryDownloadUrlRequest {
            key,
            restore_keys,
            version,
        } = req.into_body();
        let query = CacheQuery {
            primary_key: non_empty(key)?,
            restore_keys,
            version: non_empty(version)?,
            scopes: scope.read_scopes(),
            repo_id: scope.repo_id.clone(),
        };
        let matched = self.storage.cache_entry_with_download_url(&query).await?;
        self.metrics.record_lookup(if matched.is_some() {
            LookupResult::Hit
        } else {
            LookupResult::Miss
        });
        Ok(twirp::Response::new(matched.map_or_else(
            Default::default,
            |matched| GetCacheEntryDownloadUrlResponse {
                ok: true,
                signed_download_url: matched.download_url,
                matched_key: matched.entry.key,
            },
        )))
    }
}

pub(super) async fn metrics(State(state): State<AppState>) -> Result<Response, HttpError> {
    let body = state.metrics.render(&state.storage.db).await?;
    Ok(([(CONTENT_TYPE, prometheus::TEXT_FORMAT)], body).into_response())
}
