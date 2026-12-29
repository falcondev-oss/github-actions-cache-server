//! Authorization from the GitHub Actions runtime token.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Header, Validation};
use serde::Deserialize;
use tokio::sync::{Mutex, OnceCell};

use crate::config::Config;
use crate::error::{Failure, Result};

/// Permission bit that allows restoring from a scope.
const READ_PERMISSION: u32 = 1;
/// Permission bit that allows saving to a scope.
const WRITE_PERMISSION: u32 = 2;

/// A cache scope the token grants, with its permission bits.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ScopeGrant {
    #[serde(rename = "Scope")]
    pub(crate) scope: String,
    #[serde(rename = "Permission")]
    pub(crate) permission: u32,
}

/// Scopes and repository a request may access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheScope {
    /// Never empty.
    pub(crate) scopes: Vec<ScopeGrant>,
    pub(crate) repo_id: String,
}

impl CacheScope {
    pub(crate) fn write_scope(&self) -> Option<&ScopeGrant> {
        self.scopes
            .iter()
            .find(|grant| grant.permission & WRITE_PERMISSION != 0)
    }

    /// Readable scope names by descending permission, the order restores search them in.
    pub(crate) fn read_scopes(&self) -> Vec<String> {
        let mut grants: Vec<ScopeGrant> = self
            .scopes
            .iter()
            .filter(|grant| grant.permission & READ_PERMISSION != 0)
            .cloned()
            .collect();
        grants.sort_by_key(|grant| std::cmp::Reverse(grant.permission));
        grants.into_iter().map(|grant| grant.scope).collect()
    }
}

/// Why a request was not authorized.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum AuthError {
    /// The token was rejected; answered with 401, which clients don't retry.
    #[error("{0}")]
    Unauthorized(&'static str),
    /// The token could not be checked; answered with 503, which clients retry.
    #[error("Token signing keys are unavailable")]
    KeysUnavailable,
}

#[derive(Debug, Deserialize)]
struct Claims {
    ac: Option<String>,
    repository_id: Option<String>,
}

/// Matches the original server's OIDC and JWKS fetch timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

const JWKS_MAX_AGE: Duration = Duration::from_mins(10);
const JWKS_COOLDOWN: Duration = Duration::from_secs(30);

/// How long a failed JWKS fetch or OIDC discovery answers for the requests after it. Shorter than
/// the 3 s `@actions/cache` waits before its first retry, so every retry gets a new attempt.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(2);

fn failed_recently(failed_at: Option<Instant>) -> bool {
    failed_at.is_some_and(|failed_at| failed_at.elapsed() < FAILURE_COOLDOWN)
}

/// A remote JWK set, cached and refetched when a token names an unknown key.
#[derive(Debug)]
struct RemoteJwks {
    url: String,
    cached: Mutex<Option<(JwkSet, Instant)>>,
    /// When the last fetch failed. Locked during a fetch, so concurrent requests share it and its
    /// outcome; requests whose key is cached never wait for it.
    failed_at: Mutex<Option<Instant>>,
}

impl RemoteJwks {
    fn new(url: String) -> Arc<Self> {
        Arc::new(Self {
            url,
            cached: Mutex::new(None),
            failed_at: Mutex::new(None),
        })
    }

    /// The keys that may have signed a token with `header`.
    async fn keys(&self, http: &reqwest::Client, header: &Header) -> Result<Vec<Jwk>> {
        if let Some(keys) = self.cached_keys(header).await {
            return Ok(keys);
        }
        let mut failed_at = self.failed_at.lock().await;
        // Another request may have fetched the set while this one waited.
        if let Some(keys) = self.cached_keys(header).await {
            return Ok(keys);
        }
        if failed_recently(*failed_at) {
            return Err(Failure::KeysUnavailable);
        }
        let set = self.fetch(http).await.map_err(|error| {
            *failed_at = Some(Instant::now());
            // `Debug` also prints the cause, such as a timeout or a DNS failure.
            tracing::warn!(?error, url = self.url, "fetching the JWKS failed");
            Failure::KeysUnavailable
        })?;
        let keys = select(&set, header);
        *self.cached.lock().await = Some((set, Instant::now()));
        drop(failed_at);
        Ok(keys)
    }

    /// `None` when the set has to be fetched. An unknown key refetches it, but at most once per
    /// cooldown.
    async fn cached_keys(&self, header: &Header) -> Option<Vec<Jwk>> {
        let cached = self.cached.lock().await;
        let (set, fetched_at) = cached.as_ref()?;
        let keys = select(set, header);
        let age = fetched_at.elapsed();
        drop(cached);
        ((!keys.is_empty() && age < JWKS_MAX_AGE) || age < JWKS_COOLDOWN).then_some(keys)
    }

    async fn fetch(&self, http: &reqwest::Client) -> reqwest::Result<JwkSet> {
        http.get(&self.url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}

fn select(set: &JwkSet, header: &Header) -> Vec<Jwk> {
    set.keys
        .iter()
        .filter(|jwk| selects(jwk, header))
        .cloned()
        .collect()
}

/// Whether `jwk` may verify a token with `header`, selected like the original server's `jose`: by
/// `kid`, key type and `alg`, and only among keys meant for verifying signatures.
fn selects(jwk: &Jwk, header: &Header) -> bool {
    let common = &jwk.common;
    let fits_algorithm = match (&jwk.algorithm, header.alg) {
        (AlgorithmParameters::RSA(_), alg) => alg.family() == AlgorithmFamily::Rsa,
        (AlgorithmParameters::EllipticCurve(key), Algorithm::ES256) => {
            key.curve == EllipticCurve::P256
        }
        (AlgorithmParameters::EllipticCurve(key), Algorithm::ES384) => {
            key.curve == EllipticCurve::P384
        }
        (AlgorithmParameters::OctetKeyPair(key), Algorithm::EdDSA) => {
            key.curve == EllipticCurve::Ed25519
        }
        _ => false,
    };
    fits_algorithm
        && header
            .kid
            .as_ref()
            .is_none_or(|kid| common.key_id.as_ref() == Some(kid))
        && common
            .public_key_use
            .as_ref()
            .is_none_or(|key_use| *key_use == PublicKeyUse::Signature)
        && common
            .key_operations
            .as_ref()
            .is_none_or(|operations| operations.contains(&KeyOperations::Verify))
        && common.key_algorithm.is_none_or(|algorithm| {
            Algorithm::try_from(algorithm).is_ok_and(|algorithm| algorithm == header.alg)
        })
}

/// Verifies runtime tokens against the configured issuer.
#[derive(Debug)]
pub(crate) struct TokenVerifier {
    issuer: String,
    audience: Option<Vec<String>>,
    skip_validation: bool,
    http: reqwest::Client,
    override_jwks: Option<Arc<RemoteJwks>>,
    discovered_jwks: OnceCell<Arc<RemoteJwks>>,
    discovery_failed_at: Mutex<Option<Instant>>,
    fallback_jwks: Arc<RemoteJwks>,
}

impl TokenVerifier {
    pub(crate) fn new(config: &Config) -> Result<Self> {
        if config.skip_token_validation {
            tracing::warn!("token validation is disabled; this must not be used in production");
        }
        let issuer = config.actions_token_issuer.clone();
        Ok(Self {
            fallback_jwks: RemoteJwks::new(format!("{issuer}/.well-known/jwks")),
            override_jwks: config
                .actions_token_jwks_url
                .as_ref()
                .map(|url| RemoteJwks::new(url.to_string())),
            discovered_jwks: OnceCell::new(),
            discovery_failed_at: Mutex::new(None),
            skip_validation: config.skip_token_validation,
            audience: config.actions_token_audience.clone(),
            issuer,
            http: reqwest::Client::builder().timeout(FETCH_TIMEOUT).build()?,
        })
    }

    /// The JWKS URL can't be derived from the issuer: an enterprise with a custom issuer value
    /// (`{host}/{enterpriseSlug}`) still serves its JWKS at `{host}`. Ask the OIDC discovery
    /// document instead.
    pub(crate) async fn discover_jwks_url(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Discovery {
            jwks_uri: Option<String>,
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let response = self.http.get(&url).send().await?;
        if !response.status().is_success() {
            return Err(Failure::msg(format!(
                "Unexpected status {}",
                response.status()
            )));
        }
        response
            .json::<Discovery>()
            .await?
            .jwks_uri
            .ok_or_else(|| Failure::msg(format!("Discovery document at {url} has no `jwks_uri`")))
    }

    async fn jwks(&self) -> Arc<RemoteJwks> {
        if let Some(jwks) = &self.override_jwks {
            return Arc::clone(jwks);
        }
        let discovered = self
            .discovered_jwks
            .get_or_try_init(|| async {
                // The cell runs one attempt at a time, so requests that waited for a failed one
                // get here next.
                if failed_recently(*self.discovery_failed_at.lock().await) {
                    return Err(());
                }
                match self.discover_jwks_url().await {
                    Ok(url) => Ok(RemoteJwks::new(url)),
                    Err(error) => {
                        *self.discovery_failed_at.lock().await = Some(Instant::now());
                        tracing::warn!(
                            ?error,
                            fallback = self.fallback_jwks.url,
                            "OIDC discovery failed; set ACTIONS_TOKEN_JWKS_URL if validation keeps \
                             failing"
                        );
                        Err(())
                    }
                }
            })
            .await;
        // The fallback is deliberately not cached, so discovery is retried after the cooldown
        // instead of pinning the process to a URL that may well be the wrong one.
        Arc::clone(discovered.unwrap_or(&self.fallback_jwks))
    }

    async fn claims(&self, token: &str) -> Result<Claims> {
        if self.skip_validation {
            return Ok(jsonwebtoken::dangerous::insecure_decode::<Claims>(token)?.claims);
        }
        let header = jsonwebtoken::decode_header(token)?;
        let keys = self.jwks().await.keys(&self.http, &header).await?;
        // The issuer and `exp` are required, `nbf` is checked when present, all without leeway.
        // The audience is checked only when configured, and then required.
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.issuer]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        if let Some(audience) = &self.audience {
            validation.set_audience(audience);
            validation.set_required_spec_claims(&["iss", "exp", "aud"]);
        } else {
            validation.validate_aud = false;
            validation.set_required_spec_claims(&["iss", "exp"]);
        }
        // Without a `kid`, several keys can match; like `jose`, the first that verifies wins.
        let mut verified = Err(Failure::msg("no matching key in JWKS"));
        for jwk in &keys {
            verified = DecodingKey::from_jwk(jwk)
                .and_then(|key| jsonwebtoken::decode::<Claims>(token, &key, &validation))
                .map(|data| data.claims)
                .map_err(Failure::from);
            if verified.is_ok() {
                break;
            }
        }
        verified
    }

    /// Authorizes a request from its `Authorization: Bearer` runtime token.
    pub(crate) async fn cache_scope(&self, headers: &HeaderMap) -> Result<CacheScope, AuthError> {
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(AuthError::Unauthorized(
                "Authorization header missing or malformed",
            ))?;
        let claims = self.claims(token).await.map_err(|error| {
            if matches!(error, Failure::KeysUnavailable) {
                return AuthError::KeysUnavailable;
            }
            tracing::debug!(reason = rejection_reason(&error), "invalid token");
            AuthError::Unauthorized("Invalid token")
        })?;
        let Some(scopes) = claims.ac.filter(|ac| !ac.is_empty()) else {
            return Err(AuthError::Unauthorized(
                "Token does not contain cache scopes",
            ));
        };
        let scopes: Vec<ScopeGrant> = serde_json::from_str(&scopes)
            .map_err(|_parse_error| AuthError::Unauthorized("Invalid JSON in cache scopes"))?;
        if scopes.is_empty() {
            return Err(AuthError::Unauthorized(
                "Token does not contain any cache scopes",
            ));
        }
        if scopes.iter().any(|grant| grant.scope.is_empty()) {
            return Err(AuthError::Unauthorized("Invalid cache scopes"));
        }
        let Some(repo_id) = claims.repository_id.filter(|id| !id.is_empty()) else {
            return Err(AuthError::Unauthorized(
                "Token does not contain repository id",
            ));
        };
        Ok(CacheScope { scopes, repo_id })
    }
}

/// Why a token was rejected, without the token or its claims: JSON errors quote the values they
/// failed on.
fn rejection_reason(error: &Failure) -> String {
    let Failure::Token(error) = error else {
        return error.to_string();
    };
    if let ErrorKind::MissingRequiredClaim(claim) = error.kind() {
        return format!("missing claim `{claim}`");
    }
    if let ErrorKind::InvalidClaimFormat(claim) = error.kind() {
        return format!("invalid claim `{claim}`");
    }
    if matches!(
        error.kind(),
        ErrorKind::Json(_) | ErrorKind::Base64(_) | ErrorKind::Utf8(_)
    ) {
        return "malformed token".to_owned();
    }
    error.to_string()
}

#[cfg(test)]
mod tests;
