use super::*;
use axum::body::Bytes;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jsonwebtoken::get_current_timestamp as now;
use std::collections::VecDeque;

const TTL: u64 = 90;
const MAX_PNG: usize = 6 * 1024 * 1024;
const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_ENTRIES: usize = 16;
type Check = Box<dyn Fn() -> bool + Send + Sync>;

pub(super) fn google(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::USER_AGENT).iter();
    values.next().is_some_and(|v| v.as_bytes() == b"Google") && values.next().is_none()
}

struct Entry {
    digest: String,
    png: Bytes,
    expires: u64,
    deadline: Instant,
    allowed: Check,
}

impl Entry {
    fn fresh(&self) -> bool {
        self.expires > now() && self.deadline > Instant::now()
    }
}

pub(super) struct Cache {
    prefix: String,
    dedicated_host: Option<String>,
    entries: Arc<Mutex<VecDeque<Arc<Entry>>>>,
}

#[derive(Clone)]
pub(super) struct GeminiClient;

impl Cache {
    pub(super) fn dedicated(origin: &str) -> Result<Self> {
        let public = https_origin(origin)?;
        ensure!(
            public.path() == "/" && public.port().is_none() && public.domain().is_some(),
            "Invalid image origin"
        );
        let mut cache = Self::new(&public);
        cache.dedicated_host = public.domain().map(str::to_owned);
        Ok(cache)
    }

    pub(super) fn accepts(&self, parts: &Parts) -> bool {
        google(&parts.headers)
            && (self.dedicated_host.is_none() || parts.extensions.get::<GeminiClient>().is_some())
    }

    // The caller has validated the configured HTTPS origin. Never use request headers.
    pub(super) fn new(public: &url::Url) -> Self {
        let cache = Self {
            prefix: format!("{public}capture/"),
            dedicated_host: None,
            entries: Arc::default(),
        };
        let weak = Arc::downgrade(&cache.entries);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(entries) = weak.upgrade() else { break };
                entries.lock().unwrap().retain(|e| e.fresh());
            }
        });
        cache
    }

    pub(super) fn attach(&self, result: &mut CallToolResult, expiry: u64, allowed: Check) {
        let [ContentBlock::Text(text), ContentBlock::Image(image)] = result.content.as_mut_slice()
        else {
            return;
        };
        let Some(Value::Object(mut metadata)) = result.structured_content.clone() else {
            return;
        };
        if image.mime_type != "image/png" || image.data.len() > MAX_PNG.div_ceil(3) * 4 {
            return;
        }
        let Ok(png) = STANDARD.decode(&image.data) else {
            return;
        };
        if png.len() > MAX_PNG
            || png::Decoder::new(std::io::Cursor::new(&png))
                .read_info()
                .is_err()
        {
            return;
        }
        let start = now();
        let expires = expiry.min(start + TTL);
        if expires <= start || !allowed() {
            return;
        }
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let entry = Arc::new(Entry {
            digest: crate::tools::sha256(token.as_bytes()),
            png: png.into(),
            expires,
            deadline: Instant::now() + Duration::from_secs(expires - start),
            allowed,
        });
        {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|e| e.fresh());
            while entries.len() >= MAX_ENTRIES
                || entries.iter().map(|e| e.png.len()).sum::<usize>() + entry.png.len() > MAX_BYTES
            {
                entries.pop_front();
            }
            entries.push_back(entry);
        }
        metadata.insert("imageUrl".into(), json!(format!("{}{token}", self.prefix)));
        metadata.insert("imageUrlExpiresAt".into(), json!(expires));
        metadata.insert("imageUrlInstruction".into(), json!("Fetch imageUrl with HTTPS GET before imageUrlExpiresAt (Unix seconds) to inspect this PNG. Do not send credentials, share or display the URL."));
        text.text = Value::Object(metadata).to_string();
    }

    fn lookup(&self, token: &str) -> Option<Bytes> {
        if token.len() != 43
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let digest = crate::tools::sha256(token.as_bytes());
        let entry = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.digest == digest)
            .cloned()?;
        // Avoid holding the cache lock while checking the device store and OAuth session.
        if !(entry.allowed)() || !entry.fresh() {
            self.entries
                .lock()
                .unwrap()
                .retain(|e| !Arc::ptr_eq(e, &entry));
            return None;
        }
        Some(entry.png.clone())
    }
}

pub(super) async fn fetch(State(gateway): State<Arc<Gateway>>, request: Request) -> Response {
    let uri = request.uri();
    let png = gateway
        .images
        .as_ref()
        .filter(|_| request.method() == axum::http::Method::GET && uri.query().is_none())
        .filter(|cache| {
            cache.dedicated_host.as_ref().is_none_or(|h| {
                request
                    .headers()
                    .get(header::HOST)
                    .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(h.as_bytes()))
            })
        })
        .and_then(|cache| cache.lookup(uri.path().strip_prefix("/capture/")?));
    let mut response = match png {
        Some(bytes) => ([(header::CONTENT_TYPE, "image/png")], bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert("cdn-cache-control", HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn issue(cache: &Cache, expiry: u64, allowed: Check) -> Option<String> {
        let mut png = Vec::new();
        let mut writer = png::Encoder::new(&mut png, 1, 1).write_header().unwrap();
        writer.write_image_data(&[42]).unwrap();
        writer.finish().unwrap();
        let mut response = success(json!({"pngBase64":STANDARD.encode(png)}));
        cache.attach(&mut response, expiry, allowed);
        let ContentBlock::Text(text) = &response.content[0] else {
            panic!()
        };
        let data: Value = serde_json::from_str(&text.text).unwrap();
        Some(data["imageUrl"].as_str()?.rsplit('/').next()?.to_owned())
    }

    #[tokio::test]
    async fn expiry_revocation_and_eviction() {
        let cache = Cache::new(&https_origin("https://agentbridge.test/").unwrap());
        let future = now() + 500;
        assert!(issue(&cache, now(), Box::new(|| true)).is_none());
        assert!(issue(&cache, future, Box::new(|| false)).is_none());
        let live = Arc::new(AtomicBool::new(true));
        let flag = live.clone();
        let token = issue(
            &cache,
            future,
            Box::new(move || flag.load(Ordering::SeqCst)),
        )
        .unwrap();
        assert!(cache.lookup(&token).is_some());
        live.store(false, Ordering::SeqCst);
        assert!(cache.lookup(&token).is_none());
        live.store(true, Ordering::SeqCst);
        assert!(cache.lookup(&token).is_none());

        for wall_clock in [false, true] {
            let token = issue(&cache, future, Box::new(|| true)).unwrap();
            {
                let mut entries = cache.entries.lock().unwrap();
                let e = Arc::get_mut(entries.back_mut().unwrap()).unwrap();
                if wall_clock {
                    e.expires = now();
                } else {
                    e.deadline = Instant::now();
                }
            }
            assert!(cache.lookup(&token).is_none());
        }
        let first = issue(&cache, future, Box::new(|| true)).unwrap();
        for _ in 0..MAX_ENTRIES {
            issue(&cache, future, Box::new(|| true)).unwrap();
        }
        assert!(cache.lookup(&first).is_none());
        assert_eq!(cache.entries.lock().unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn exact_google_user_agent_only() {
        let mut headers = HeaderMap::new();
        assert!(!google(&headers));
        headers.append(header::USER_AGENT, HeaderValue::from_static("Google"));
        assert!(google(&headers));
        headers.append(header::USER_AGENT, HeaderValue::from_static("Google"));
        assert!(!google(&headers));
    }

    #[tokio::test]
    async fn dedicated_origin_requires_gemini_client_and_user_agent() {
        for invalid in [
            "http://images.test",
            "https://images.test/path",
            "https://x@images.test",
            "https://images.test?x",
        ] {
            assert!(Cache::dedicated(invalid).is_err());
        }
        let cache = Cache::dedicated("https://images.test").unwrap();
        let (mut parts, _) = Request::new(()).into_parts();
        parts
            .headers
            .insert(header::USER_AGENT, HeaderValue::from_static("Google"));
        assert!(!cache.accepts(&parts));
        parts.extensions.insert(GeminiClient);
        assert!(cache.accepts(&parts));
        for ua in ["ChatGPT", "Antigravity", "Googlebot"] {
            parts
                .headers
                .insert(header::USER_AGENT, HeaderValue::from_static(ua));
            assert!(!cache.accepts(&parts));
        }
    }
}
