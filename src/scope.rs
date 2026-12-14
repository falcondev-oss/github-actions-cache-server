//! Authorization from the GitHub Actions runtime token.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Header, Validation};
use serde::Deserialize;
use tokio::sync::{OnceCell, RwLock};

use crate::config::Config;
use crate::error::{Failure, Result};
use crate::sharded::Sharded;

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
    /// Readable scope names by descending permission, the order restores search them in.
    read_scopes: Vec<String>,
    write_scope: Option<String>,
    pub(crate) repo_id: String,
}

impl CacheScope {
    pub(crate) fn new(grants: &[ScopeGrant], repo_id: String) -> Self {
        let mut readable: Vec<&ScopeGrant> = grants
            .iter()
            .filter(|grant| grant.permission & READ_PERMISSION != 0)
            .collect();
        readable.sort_by_key(|grant| std::cmp::Reverse(grant.permission));
        Self {
            read_scopes: readable
                .into_iter()
                .map(|grant| grant.scope.clone())
                .collect(),
            write_scope: grants
                .iter()
                .find(|grant| grant.permission & WRITE_PERMISSION != 0)
                .map(|grant| grant.scope.clone()),
            repo_id,
        }
    }

    /// The first writable scope, which saves go to.
    pub(crate) fn write_scope(&self) -> Option<&str> {
        self.write_scope.as_deref()
    }

    /// Readable scope names by descending permission, the order restores search them in.
    pub(crate) fn read_scopes(&self) -> &[String] {
        &self.read_scopes
    }
}

/// Why a request was not authorized; always answered with 401.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Unauthorized(pub(crate) &'static str);

#[derive(Debug, Deserialize)]
struct Claims {
    ac: Option<String>,
    repository_id: Option<String>,
    /// Only read once validation checked it is a timestamp.
    exp: Option<serde_json::Value>,
}

/// Matches the original server's OIDC and JWKS fetch timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

const JWKS_MAX_AGE: Duration = Duration::from_mins(10);
const JWKS_COOLDOWN: Duration = Duration::from_secs(30);
/// How long an authorized token is trusted without verifying it again; never past its `exp`.
const TOKEN_CACHE_LIFETIME: Duration = Duration::from_mins(1);
/// Bounds the memory of remembered tokens.
const MAX_CACHED_TOKENS: usize = 4096;

/// A fetched JWK set with its keys parsed once.
#[derive(Debug)]
struct KeySet {
    /// `None` for a key that can't be used.
    keys: Vec<(Jwk, Option<DecodingKey>)>,
    fetched_at: Instant,
}

impl KeySet {
    fn new(set: JwkSet) -> Self {
        Self {
            keys: set
                .keys
                .into_iter()
                .map(|jwk| {
                    let key = DecodingKey::from_jwk(&jwk).ok();
                    (jwk, key)
                })
                .collect(),
            fetched_at: Instant::now(),
        }
    }

    fn knows(&self, header: &Header) -> bool {
        self.keys.iter().any(|(jwk, _)| selects(jwk, header))
    }

    /// Without a `kid`, several keys can match; like `jose`, the first that verifies wins.
    fn verify(&self, header: &Header, token: &str, validation: &Validation) -> Result<Claims> {
        let mut verified = Err(Failure::msg("no matching key in JWKS"));
        for (_, key) in self.keys.iter().filter(|(jwk, _)| selects(jwk, header)) {
            verified = key
                .as_ref()
                .ok_or_else(|| Failure::msg("unusable key in JWKS"))
                .and_then(|key| Ok(jsonwebtoken::decode::<Claims>(token, key, validation)?.claims));
            if verified.is_ok() {
                break;
            }
        }
        verified
    }
}

/// A remote JWK set, cached and refetched when a token names an unknown key.
#[derive(Debug)]
struct RemoteJwks {
    url: String,
    cached: RwLock<Option<KeySet>>,
}

impl RemoteJwks {
    fn new(url: String) -> Arc<Self> {
        Arc::new(Self {
            url,
            cached: RwLock::new(None),
        })
    }

    /// Verifies `token` against the keys that may have signed a token with `header`.
    async fn verify(
        &self,
        http: &reqwest::Client,
        header: &Header,
        token: &str,
        validation: &Validation,
    ) -> Result<Claims> {
        if let Some(set) = self.cached.read().await.as_ref() {
            let age = set.fetched_at.elapsed();
            // An unknown key refetches the set, but at most once per cooldown.
            if (age < JWKS_MAX_AGE && set.knows(header)) || age < JWKS_COOLDOWN {
                return set.verify(header, token, validation);
            }
        }
        let set: JwkSet = http
            .get(&self.url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let set = KeySet::new(set);
        let verified = set.verify(header, token, validation);
        *self.cached.write().await = Some(set);
        verified
    }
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

/// A token's scope and when it stops being trusted without verifying it again.
type Authorized = (Arc<CacheScope>, Instant);

/// Verifies runtime tokens against the configured issuer.
#[derive(Debug)]
pub(crate) struct TokenVerifier {
    issuer: String,
    audience: Option<Vec<String>>,
    skip_validation: bool,
    http: reqwest::Client,
    override_jwks: Option<Arc<RemoteJwks>>,
    discovered_jwks: OnceCell<Arc<RemoteJwks>>,
    fallback_jwks: Arc<RemoteJwks>,
    /// Authorized tokens, so a job's repeated requests skip verification. Looked up by the token
    /// itself: hashing it on every request costs more than the bytes it saves.
    authorized: Sharded<Authorized>,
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
            authorized: Sharded::default(),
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
            .get_or_try_init(|| async { self.discover_jwks_url().await.map(RemoteJwks::new) })
            .await;
        match discovered {
            Ok(jwks) => Arc::clone(jwks),
            Err(error) => {
                tracing::warn!(
                    %error,
                    fallback = self.fallback_jwks.url,
                    "OIDC discovery failed; set ACTIONS_TOKEN_JWKS_URL if validation keeps failing"
                );
                // Deliberately not cached, so the next request retries discovery instead of
                // pinning the process to a URL that may well be the wrong one.
                Arc::clone(&self.fallback_jwks)
            }
        }
    }

    async fn claims(&self, token: &str) -> Result<Claims> {
        if self.skip_validation {
            return Ok(jsonwebtoken::dangerous::insecure_decode::<Claims>(token)?.claims);
        }
        let header = jsonwebtoken::decode_header(token)?;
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
        self.jwks()
            .await
            .verify(&self.http, &header, token, &validation)
            .await
    }

    /// Authorizes a request from its `Authorization: Bearer` runtime token.
    pub(crate) async fn cache_scope(
        &self,
        headers: &HeaderMap,
    ) -> Result<Arc<CacheScope>, Unauthorized> {
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(Unauthorized("Authorization header missing or malformed"))?;
        if let Some((scope, expires_at)) = self.authorized.read(token).get(token)
            && Instant::now() < *expires_at
        {
            return Ok(Arc::clone(scope));
        }
        let claims = self.claims(token).await.map_err(|error| {
            tracing::debug!(reason = rejection_reason(&error), "invalid token");
            Unauthorized("Invalid token")
        })?;
        let Some(scopes) = claims.ac.filter(|ac| !ac.is_empty()) else {
            return Err(Unauthorized("Token does not contain cache scopes"));
        };
        let scopes: Vec<ScopeGrant> = serde_json::from_str(&scopes)
            .map_err(|_parse_error| Unauthorized("Invalid JSON in cache scopes"))?;
        if scopes.is_empty() {
            return Err(Unauthorized("Token does not contain any cache scopes"));
        }
        if scopes.iter().any(|grant| grant.scope.is_empty()) {
            return Err(Unauthorized("Invalid cache scopes"));
        }
        let Some(repo_id) = claims.repository_id.filter(|id| !id.is_empty()) else {
            return Err(Unauthorized("Token does not contain repository id"));
        };
        let scope = Arc::new(CacheScope::new(&scopes, repo_id));
        if let Some(lifetime) = self.trusted_for(claims.exp.as_ref()) {
            self.remember(token, Arc::clone(&scope), lifetime);
        }
        Ok(scope)
    }

    /// How long an authorized token may be trusted without verifying it again: until its `exp`
    /// at most, which an unvalidated token is not held to.
    fn trusted_for(&self, exp: Option<&serde_json::Value>) -> Option<Duration> {
        if self.skip_validation {
            return Some(TOKEN_CACHE_LIFETIME);
        }
        let exp = Duration::from_secs(exp?.as_u64()?);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        Some(exp.checked_sub(now)?.min(TOKEN_CACHE_LIFETIME))
    }

    fn remember(&self, token: &str, scope: Arc<CacheScope>, lifetime: Duration) {
        let Some(expires_at) = Instant::now().checked_add(lifetime) else {
            return;
        };
        let max = Sharded::<Authorized>::capacity_per_shard(MAX_CACHED_TOKENS);
        let mut authorized = self.authorized.write(token);
        if authorized.len() >= max {
            let now = Instant::now();
            authorized.retain(|_, (_, until)| now < *until);
            if authorized.len() >= max {
                authorized.clear();
            }
        }
        authorized.insert(token.to_owned(), (scope, expires_at));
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
