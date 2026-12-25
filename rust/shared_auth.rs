use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use tokio::sync::watch;
use url::Url;

use crate::shared_store::Owner;

#[derive(Clone, Deserialize)]
pub struct Claims {
    // Never accept a PIN binding from an external JWT.
    #[serde(skip)]
    pub pin_device: Option<String>,
    #[serde(skip)]
    pub capture_session: String,
    #[serde(skip)]
    pub pin_audit_id:Option<String>,
    #[serde(skip)]
    pub capture_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub exp: u64,
    iss: String,
    sub: String,
    #[serde(default)]
    scope: String,
    gty: Option<String>,
    email: Option<String>,
    #[serde(default)]
    email_verified: bool,
}

impl Claims {
    pub(crate) fn for_pin(owner: &Owner, device: &str, exp: u64, scope: String) -> Self {
        Self {
            exp,
            iss: owner.issuer.clone(),
            sub: owner.subject.clone(),
            scope,
            gty: None,
            email: None,
            email_verified: false,
            pin_device: Some(device.to_owned()),
            capture_session: String::new(),
            pin_audit_id:None,
            capture_live: None,
        }
    }
    pub fn verified_email(&self) -> Option<&str> {
        self.email.as_deref().filter(|email| {
            self.email_verified
                && email.len() <= 254
                && email.contains('@')
                && !email
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
        })
    }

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
    last_attempt: Option<Instant>,
    refresh_failed: bool,
    refresh: Option<watch::Receiver<bool>>,
}

const REFRESH_AGE: Duration = Duration::from_secs(300);
pub(super) const RETRY_INTERVAL: Duration = Duration::from_secs(10);
const MAX_KEY_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug)]
pub(super) struct SigningKeysUnavailable;

impl std::fmt::Display for SigningKeysUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OAuth signing keys are temporarily unavailable")
    }
}

impl std::error::Error for SigningKeysUnavailable {}

pub struct Auth {
    client: reqwest::Client,
    validation: Validation,
    jwks_url: Url,
    cache: Arc<Mutex<Cache>>,
}

impl Auth {
    pub async fn new(issuer: &str, audience: &str) -> Result<Self> {
        Self::from_issuer(issuer, audience, false).await
    }

    pub async fn for_setup(issuer: &str, audience: &str) -> Result<Self> {
        Self::from_issuer(issuer, audience, true).await
    }

    async fn from_issuer(issuer: &str, audience: &str, setup: bool) -> Result<Self> {
        let authority = https_origin(issuer)?;
        ensure!(
            authority.path() == "/" && authority.as_str() == issuer,
            "Use the exact canonical HTTPS OAuth issuer with a trailing slash"
        );
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(7))
            .build()?;
        Self::discover(authority, audience, client, setup).await
    }

    async fn discover(
        authority: Url,
        audience: &str,
        client: reqwest::Client,
        setup: bool,
    ) -> Result<Self> {
        #[derive(Deserialize)]
        struct Discovery {
            issuer: String,
            jwks_uri: String,
            #[serde(default)]
            code_challenge_methods_supported: Vec<String>,
        }
        let issuer = authority.as_str();
        let discovery: Discovery = client
            .get(authority.join(".well-known/openid-configuration")?)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let jwks_url = Url::parse(&discovery.jwks_uri)?;
        ensure!(
            discovery.issuer == issuer
                && jwks_url.scheme() == authority.scheme()
                && jwks_url.origin() == authority.origin()
                && url_has_no_credentials_query_or_fragment(&jwks_url),
            "OAuth discovery issuer or JWKS origin does not match configuration"
        );
        ensure!(
            !setup
                || discovery
                    .code_challenge_methods_supported
                    .iter()
                    .any(|method| method == "S256"),
            "Auth0 discovery must advertise Authorization Code PKCE with S256"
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
            cache: Arc::new(Mutex::new(Cache {
                keys,
                updated: now,
                last_attempt: None,
                refresh_failed: false,
                refresh: None,
            })),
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
        let refresh = {
            let mut cache = self.cache.lock().unwrap();
            let key = cache.keys.find(&kid).cloned();
            let age = cache.updated.elapsed();
            if (age >= REFRESH_AGE || key.is_none())
                && cache.refresh.is_none()
                && cache
                    .last_attempt
                    .is_none_or(|attempt| attempt.elapsed() >= RETRY_INTERVAL)
            {
                self.start_refresh(&mut cache);
            }
            if let Some(key) = key.filter(|_| age < MAX_KEY_AGE) {
                drop(cache);
                return self.decode(token, &key);
            }
            cache.refresh.clone()
        };
        if let Some(mut refresh) = refresh {
            let _ = refresh.changed().await;
        }
        let jwk = {
            let cache = self.cache.lock().unwrap();
            if cache.updated.elapsed() >= MAX_KEY_AGE {
                return Err(SigningKeysUnavailable.into());
            }
            match cache.keys.find(&kid) {
                Some(key) => key.clone(),
                None if cache.refresh_failed => return Err(SigningKeysUnavailable.into()),
                None => anyhow::bail!("Unknown OAuth key ID"),
            }
        };
        self.decode(token, &jwk)
    }

    fn start_refresh(&self, cache: &mut Cache) {
        let (done, refresh) = watch::channel(false);
        cache.last_attempt = Some(Instant::now());
        cache.refresh = Some(refresh);
        let shared_cache = self.cache.clone();
        let client = self.client.clone();
        let url = self.jwks_url.clone();
        // A request that initiated refresh can be canceled without canceling it for other callers.
        tokio::spawn(async move {
            let keys = read_keys(&client, &url).await;
            let mut cache = shared_cache.lock().unwrap();
            cache.refresh_failed = keys.is_err();
            if let Ok(keys) = keys {
                cache.keys = keys;
                cache.updated = Instant::now();
            }
            cache.refresh = None;
            let _ = done.send(true);
        });
    }

    fn decode(&self, token: &str, jwk: &jsonwebtoken::jwk::Jwk) -> Result<Claims> {
        let key = DecodingKey::from_jwk(jwk)?;
        Ok(decode::<Claims>(token, &key, &self.validation)?.claims)
    }
}

pub fn https_origin(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url_has_no_credentials_query_or_fragment(&url),
        "Expected an HTTPS URL without credentials, query or fragment"
    );
    Ok(url)
}

fn url_has_no_credentials_query_or_fragment(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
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

// A generated test-only RSA key for the isolated OAuth issuer.
#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get,
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;
    use tokio::{
        net::TcpListener,
        sync::{Notify, Semaphore},
        task::JoinHandle,
        time::timeout,
    };

    use super::*;

    const AUDIENCE: &str = "https://agentbridge.test/mcp";
    const MODULUS: &str = "vl623KueY5ZstPAYOyXoUMjzXIHTRT3TfMx7XS4LPT9Wud18pPSm0FhnDpdL0tATWAQ-vomv5RoUuaOnnwgC6yX40qZcLlyy-LpamE1UrngReufpENiHYBYs5aTQZTM_JohSyxrSE0rD1um8bdZtMRvyOHCWnJu0_aut-nAY6tDDcjZe1bnZKY3TVOYO1GmaZ1l7HGlxRSiVD3lrVjYkAqYdrDP2Ry5xevIUIZ72jUoBowQbkEbL3aeaRpYMrmDHQAY8cSYYKWEqkxh5nR5FRJ183ffcUyGcOpcACUd6kZO07SngAoX8j4QavY8KOfGI8dIm_0FQgmICFP4N_gtkqQ";
    const SIGNING_KEY_DER_BASE64: &str = "MIIEpAIBAAKCAQEAvl623KueY5ZstPAYOyXoUMjzXIHTRT3TfMx7XS4LPT9Wud18\
    pPSm0FhnDpdL0tATWAQ+vomv5RoUuaOnnwgC6yX40qZcLlyy+LpamE1UrngReufp\
    ENiHYBYs5aTQZTM/JohSyxrSE0rD1um8bdZtMRvyOHCWnJu0/aut+nAY6tDDcjZe\
    1bnZKY3TVOYO1GmaZ1l7HGlxRSiVD3lrVjYkAqYdrDP2Ry5xevIUIZ72jUoBowQb\
    kEbL3aeaRpYMrmDHQAY8cSYYKWEqkxh5nR5FRJ183ffcUyGcOpcACUd6kZO07Sng\
    AoX8j4QavY8KOfGI8dIm/0FQgmICFP4N/gtkqQIDAQABAoIBAHSuhvRgeFdf9sc8\
    Ng3i4S7KzGcR59WT3JGsn5xwQVFMBjMr718H2UrwNFJ8J2xSPtj+2RpeOCJ7RuK1\
    zWKrPWa1wnoSn4OHK+dKCYc6NsItM8GabX72yJr7XI9w4o50x6steVml2ccbV0fd\
    wbGs8QZds6wmTho1Ucz9skhC9vLM7NwfVeDpuOBFmF4BYpr5HzanQ56yEkVbGQpw\
    SpO41HptrqONA7/fGfXubdUcWQ6E2x4uf1Bwx4y5R6iTNseG4tFPkFRlaf+sJdZF\
    DhNcf3vJM1jkbTb2M5PvzY3pnujR/mwt7eaXjmoSCnkbmS/zir/3o4zmAQZDJMMA\
    nYAbIaUCgYEAzCoaIDCtZldXuMzAffdNb9RWENOibmCRdM15pT97LQpdBNYQp7Gs\
    qHsYKtAVURgSiD69Faj4+iOdvpN7hUO84VE8hqOgjJr8Vh75aLM8Jyi7ts8Bdi38\
    kjVlmqkO1WxqYu0QAAyFSX/IEw8GlFmvjIHXWlaHlL38iMemUB1DossCgYEA7rQG\
    O2sZzs3CiwGhwQq3rKtUd1fM+gm68k+XPHSvm0xE1T+gkv5JohDsFSFEUaceUMuE\
    bkt89F4WwT70himn9+dQ9jp9d8rzK1QkVzzh7Wq0xCO6N6arGyZ1PZjRxabCK6pN\
    9IEhYWsb1Tzp1tHX9Yt9YWP03qUy+TPQ8Q48Q9sCgYB/yapok481C15AsQea0HuL\
    j1//UDfO1mq0rReCsuUqH95w9HugOrlTCxjpUyzEgUi4NmyrbgPIrRpC+pTJqMhE\
    T1CPBUOsPiXK0cBSJD12VSyJE7BahBYefYWG9GHwe9dq6+6j2TJj+rMEGteHa0tR\
    qsNcK+TY2MGD61LRuj9nWQKBgQCraY+IH7LatRtc4wEbNO0NC8OOJ/jEHTSoSMtb\
    2Jc6OBy93gEbTYvm26wMyGTdFdtJPbyNz5udh+tjPiguJ7+839ld2Ea9PXo9xSCL\
    nObIrPW+W8GfsQnyZz2NzC3nd4a8AIIWcJxd7qKAEEwDvZENfOu+gh8Xux3Noo4K\
    bKSOPQKBgQCRDQMgn+1bEaNrZhrZW8X/4ne1h9/5QFguZ/4oXc0ebdFlFMMiPslY\
    quu6+I+Y41LZtY4eTQ+gVPbWfT/2EXYmZHp5OiF8MLtsmvJhDxi231WAp14I/jGf\
    WlfcxiOlmfZ5mvD+cETzUqvHg99qhpPYvNdTAyRMtWXMuAPsubcsxA==";

    struct Jwks {
        url: Url,
        kids: Mutex<Vec<&'static str>>,
        calls: AtomicUsize,
        entered: Notify,
        slow: AtomicBool,
        fail: AtomicBool,
        release: Semaphore,
    }

    pub(crate) struct Issuer {
        state: Arc<Jwks>,
        server: JoinHandle<()>,
    }

    impl Drop for Issuer {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Issuer {
        pub(crate) async fn start() -> Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let state = Arc::new(Jwks {
                url: Url::parse(&format!("http://{}/", listener.local_addr()?))?,
                kids: Mutex::new(vec!["original"]),
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                slow: AtomicBool::new(false),
                fail: AtomicBool::new(false),
                release: Semaphore::new(0),
            });
            let router = Router::new()
                .route("/.well-known/openid-configuration", get(|State(state): State<Arc<Jwks>>| async move {
                    Json(json!({"issuer":state.url.as_str(),"jwks_uri":state.url.join("jwks").unwrap().as_str()}))
                }))
                .route("/jwks", get(|State(state): State<Arc<Jwks>>| async move {
                    state.calls.fetch_add(1, Ordering::SeqCst);
                    state.entered.notify_one();
                    if state.slow.load(Ordering::SeqCst) {
                        state.release.acquire().await.unwrap().forget();
                    }
                    if state.fail.load(Ordering::SeqCst) {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let keys: Vec<_> = state.kids.lock().unwrap().iter().map(|kid| {
                        json!({"kty":"RSA","kid":kid,"alg":"RS256","n":MODULUS,"e":"AQAB"})
                    }).collect();
                    Json(json!({"keys":keys})).into_response()
                }))
                .with_state(state.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Ok(Self { state, server })
        }

        pub(crate) fn url(&self) -> &str {
            self.state.url.as_str()
        }

        pub(crate) async fn auth(&self) -> Result<Auth> {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(7))
                .build()?;
            Auth::discover(self.state.url.clone(), AUDIENCE, client, false).await
        }

        pub(crate) fn set_jwks(&self, kids: &[&'static str], available: bool) {
            *self.state.kids.lock().unwrap() = kids.to_vec();
            self.state.fail.store(!available, Ordering::SeqCst);
        }

        pub(crate) fn token(&self, subject: &str, kid: &str) -> Result<String> {
            self.token_with(subject, kid, json!({}))
        }

        pub(crate) fn token_with(
            &self,
            subject: &str,
            kid: &str,
            overrides: serde_json::Value,
        ) -> Result<String> {
            let mut header = Header::new(Algorithm::RS256);
            header.kid = Some(kid.into());
            let exp = jsonwebtoken::get_current_timestamp() + 1800;
            let mut claims = json!({"iss":self.url(),"aud":AUDIENCE,"sub":subject,"exp":exp,"scope":"files:read dev:execute"});
            claims
                .as_object_mut()
                .unwrap()
                .extend(overrides.as_object().unwrap().clone());
            Ok(encode(
                &header,
                &claims,
                &EncodingKey::from_rsa_der(&STANDARD.decode(SIGNING_KEY_DER_BASE64)?),
            )?)
        }

        async fn wait_calls(&self, count: usize) -> Result<()> {
            timeout(Duration::from_secs(3), async {
                while self.calls() < count {
                    self.state.entered.notified().await;
                }
            })
            .await?;
            Ok(())
        }

        fn calls(&self) -> usize {
            self.state.calls.load(Ordering::SeqCst)
        }
    }

    fn age_cache(auth: &Auth, age: Duration) {
        let mut cache = auth.cache.lock().unwrap();
        cache.updated = Instant::now() - age;
        cache.last_attempt = Some(Instant::now() - RETRY_INTERVAL);
    }

    #[tokio::test]
    async fn unknown_kid_joins_one_refresh_without_blocking_known_tokens() -> Result<()> {
        let issuer = Issuer::start().await?;
        let auth = Arc::new(issuer.auth().await?);
        let original = issuer.token("owner", "original")?;
        let rotated = issuer.token("owner", "rotated")?;
        // A new kid immediately after startup must be able to trigger a refresh.
        issuer.state.slow.store(true, Ordering::SeqCst);
        issuer.set_jwks(&["original", "rotated"], true);
        let first = tokio::spawn({
            let (auth, token) = (auth.clone(), rotated.clone());
            async move { auth.verify(&token).await }
        });
        issuer.wait_calls(2).await?;
        first.abort();
        let mut joiners = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (auth, token) = (auth.clone(), rotated.clone());
            joiners.spawn(async move { auth.verify(&token).await });
        }
        assert!(
            timeout(Duration::from_millis(30), joiners.join_next())
                .await
                .is_err()
        );
        for _ in 0..8 {
            assert!(
                timeout(Duration::from_millis(500), auth.verify(&original))
                    .await??
                    .allows("dev:execute")
            );
        }
        assert_eq!(issuer.calls(), 2);
        assert!(joiners.try_join_next().is_none());
        issuer.state.release.add_permits(1);
        while let Some(result) = timeout(Duration::from_secs(3), joiners.join_next()).await? {
            assert!(result??.owner().is_some());
        }
        assert_eq!(issuer.calls(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn slow_failed_refresh_keeps_stale_keys_until_expiry_and_recovers() -> Result<()> {
        let issuer = Issuer::start().await?;
        let auth = issuer.auth().await?;
        let original = issuer.token("owner", "original")?;
        let unknown = issuer.token("owner", "unknown")?;
        issuer.state.fail.store(true, Ordering::SeqCst);
        issuer.state.slow.store(true, Ordering::SeqCst);
        age_cache(&auth, REFRESH_AGE);
        timeout(Duration::from_millis(500), auth.verify(&original)).await??;
        issuer.wait_calls(2).await?;
        issuer.state.release.add_permits(1);
        assert!(
            timeout(Duration::from_secs(3), auth.verify(&unknown))
                .await?
                .err()
                .unwrap()
                .is::<SigningKeysUnavailable>()
        );
        auth.verify(&original).await?;
        assert_eq!(issuer.calls(), 2);

        // A failed refresh must never extend the stale-key grace period.
        age_cache(&auth, MAX_KEY_AGE);
        let mut expired = std::pin::pin!(auth.verify(&original));
        assert!(
            timeout(Duration::from_millis(30), expired.as_mut())
                .await
                .is_err()
        );
        issuer.wait_calls(3).await?;
        issuer.state.release.add_permits(1);
        assert!(
            timeout(Duration::from_secs(3), expired)
                .await?
                .err()
                .unwrap()
                .is::<SigningKeysUnavailable>()
        );
        assert!(auth.verify(&original).await.is_err());
        assert_eq!(issuer.calls(), 3);
        issuer.state.slow.store(false, Ordering::SeqCst);
        issuer.state.fail.store(false, Ordering::SeqCst);
        age_cache(&auth, MAX_KEY_AGE);
        timeout(Duration::from_secs(3), auth.verify(&original)).await??;
        assert_eq!(issuer.calls(), 4);
        Ok(())
    }
}
