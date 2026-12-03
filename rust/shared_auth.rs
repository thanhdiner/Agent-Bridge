use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use tokio::sync::Mutex;
use url::Url;

use crate::shared_store::Owner;

#[derive(Clone, Deserialize)]
pub struct Claims {
    iss: String,
    sub: String,
    #[serde(default)]
    scope: String,
    gty: Option<String>,
}

impl Claims {
    pub fn allows(&self, scope: &str) -> bool {
        self.scope
            .split_ascii_whitespace()
            .any(|item| item == scope)
    }

    pub fn owner(&self) -> Option<Owner> {
        (self.gty.as_deref() != Some("client-credentials")
            && !self.sub.ends_with("@clients")
            && !self.sub.trim().is_empty()
            && self.sub.len() <= 512)
            .then(|| Owner {
                issuer: self.iss.clone(),
                subject: self.sub.clone(),
            })
    }
}

struct Cache {
    keys: JwkSet,
    updated: Instant,
    last_attempt: Instant,
}

pub struct Auth {
    client: reqwest::Client,
    validation: Validation,
    jwks_url: Url,
    cache: Mutex<Cache>,
}

impl Auth {
    pub async fn new(issuer: &str, audience: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: String,
            jwks_uri: String,
        }
        let authority = https_origin(issuer)?;
        ensure!(
            authority.path() == "/" && authority.as_str() == issuer,
            "Use the exact canonical HTTPS OAuth issuer with a trailing slash"
        );
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(7))
            .build()?;
        let discovery: Discovery = client
            .get(authority.join(".well-known/openid-configuration")?)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let jwks_url = https_origin(&discovery.jwks_uri)?;
        ensure!(
            discovery.issuer == issuer && jwks_url.origin() == authority.origin(),
            "OAuth discovery issuer or JWKS origin does not match configuration"
        );
        let keys = read_keys(&client, &jwks_url).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[issuer]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        let now = Instant::now();
        Ok(Self {
            client,
            validation,
            jwks_url,
            cache: Mutex::new(Cache {
                keys,
                updated: now,
                last_attempt: now,
            }),
        })
    }

    pub async fn verify(&self, token: &str) -> Result<Claims> {
        ensure!(token.len() <= 16_384, "OAuth token exceeds limit");
        let header = decode_header(token)?;
        ensure!(
            header.alg == Algorithm::RS256,
            "Unexpected OAuth signing algorithm"
        );
        let kid = header
            .kid
            .filter(|kid| !kid.is_empty() && kid.len() <= 256)
            .context("Missing valid OAuth key ID")?;
        let mut cache = self.cache.lock().await;
        let known = cache.keys.find(&kid).is_some();
        if cache.updated.elapsed() >= Duration::from_secs(300) || !known {
            if cache.last_attempt.elapsed() >= Duration::from_secs(10) {
                cache.last_attempt = Instant::now();
                if let Ok(keys) = read_keys(&self.client, &self.jwks_url).await {
                    cache.keys = keys;
                    cache.updated = Instant::now();
                }
            }
            ensure!(
                cache.updated.elapsed() < Duration::from_secs(3600),
                "OAuth keys have expired"
            );
        }
        let jwk = cache.keys.find(&kid).context("Unknown OAuth key ID")?;
        let key = DecodingKey::from_jwk(jwk)?;
        drop(cache);
        Ok(decode::<Claims>(token, &key, &self.validation)?.claims)
    }
}

pub fn https_origin(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Expected an HTTPS URL without credentials, query or fragment"
    );
    Ok(url)
}

async fn read_keys(client: &reqwest::Client, url: &Url) -> Result<JwkSet> {
    let keys: JwkSet = client
        .get(url.clone())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        !keys.keys.is_empty() && keys.keys.len() <= 32,
        "Invalid number of OAuth keys"
    );
    Ok(keys)
}
