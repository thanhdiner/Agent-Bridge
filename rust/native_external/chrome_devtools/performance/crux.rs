use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use url::{Host, Url};

const ENDPOINT: &str = "https://chromeuxreport.googleapis.com/v1/records:queryRecord";
const METRICS: [(&str, &str, bool); 7] = [
    ("LCP", "largest_contentful_paint", false),
    (
        "TTFB",
        "largest_contentful_paint_image_time_to_first_byte",
        false,
    ),
    (
        "Load delay",
        "largest_contentful_paint_image_resource_load_delay",
        false,
    ),
    (
        "Load duration",
        "largest_contentful_paint_image_resource_load_duration",
        false,
    ),
    (
        "Render delay",
        "largest_contentful_paint_image_element_render_delay",
        false,
    ),
    ("INP", "interaction_to_next_paint", false),
    ("CLS", "cumulative_layout_shift", true),
];

pub(super) struct Crux {
    client: Client,
    key: String,
}

impl Crux {
    pub(super) fn configured() -> Option<Self> {
        let key = std::env::var("AGENTBRIDGE_CRUX_API_KEY").ok()?;
        if key.trim().is_empty() {
            return None;
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(4))
            .build()
            .ok()?;
        Some(Self { client, key })
    }

    pub(super) async fn field_lines(&self, page: &str) -> Vec<String> {
        let Some(url) = public_url(page) else {
            return Vec::new();
        };
        let Some(host) = url.host_str() else {
            return Vec::new();
        };
        let allowed =
            tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host((host, 0))).await;
        let Ok(Ok(addresses)) = allowed else {
            return Vec::new();
        };
        let addresses: Vec<_> = addresses.collect();
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| !crate::native_external::fetch::is_public(address.ip()))
        {
            return Vec::new();
        }
        let origin = url.origin().ascii_serialization();
        self.query_fields(ENDPOINT, url.as_str(), &origin).await
    }

    async fn query_fields(&self, endpoint: &str, url: &str, origin: &str) -> Vec<String> {
        let (page, origin) = tokio::join!(
            self.query(endpoint, "url", url),
            self.query(endpoint, "origin", origin),
        );
        let mut lines = field_lines(
            page.as_ref().ok().and_then(Option::as_ref),
            origin.as_ref().ok().and_then(Option::as_ref),
        );
        if page.is_err() || origin.is_err() {
            lines.push("Some CrUX field data could not be retrieved.".into());
        }
        lines
    }

    async fn query(&self, endpoint: &str, field: &str, site: &str) -> Result<Option<Value>, ()> {
        let metrics: Vec<_> = METRICS.iter().map(|(_, key, _)| *key).collect();
        let mut endpoint = Url::parse(endpoint).map_err(|_| ())?;
        endpoint.query_pairs_mut().append_pair("key", &self.key);
        let response = self
            .client
            .post(endpoint)
            .json(&json!({(field):site,"metrics":metrics}))
            .send()
            .await
            .map_err(|_| ())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let value: Value = response
            .error_for_status()
            .map_err(|_| ())?
            .json()
            .await
            .map_err(|_| ())?;
        if !value["record"]["metrics"].is_object() {
            return Err(());
        }
        Ok(Some(value))
    }
}

fn public_url(page: &str) -> Option<Url> {
    let mut url = Url::parse(page).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.host(), Some(Host::Domain(domain)) if domain.contains('.')
            && ![".local", ".localhost", ".internal", ".test", ".invalid", ".example"].iter()
                .any(|suffix| domain.trim_end_matches('.').ends_with(suffix)))
    {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn field_lines(page: Option<&Value>, origin: Option<&Value>) -> Vec<String> {
    let mut output = Vec::new();
    for (index, (label, key, unitless)) in METRICS.into_iter().enumerate() {
        let field = |record: &Value| {
            let metric = &record["record"]["metrics"][key]["percentiles"]["p75"];
            metric
                .as_f64()
                .or_else(|| metric.as_str()?.parse().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        };
        let Some((number, scope)) = page
            .and_then(field)
            .map(|n| (n, "url"))
            .or_else(|| origin.and_then(field).map(|n| (n, "origin")))
        else {
            continue;
        };
        if output.is_empty() {
            output.push("Metrics (field / real users):".into());
        }
        let value = if unitless {
            format!("{number:.2}")
        } else {
            format!("{number:.0} ms")
        };
        let indent = if (1..=4).contains(&index) {
            "    "
        } else {
            "  "
        };
        output.push(format!("{indent}- {label}: {value} (scope: {scope})"));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};

    #[tokio::test]
    async fn crux_uses_url_and_origin_records_without_sending_query_or_fragment() {
        assert!(public_url("http://192.168.1.1/").is_none());
        assert!(public_url("https://device.local/").is_none());
        assert!(public_url("http://user:secret@example.com/").is_none());
        let page = public_url("https://www.example.com/path?token=example#section").unwrap();
        let fixture = Router::new().route(
            "/",
            post(|Json(body): Json<Value>| async move {
                if body["url"] == "https://www.example.com/path" {
                    (
                        StatusCode::OK,
                        Json(json!({"record":{"metrics":{
                            "largest_contentful_paint":{"percentiles":{"p75":1298}}
                        }}})),
                    )
                } else if body["origin"] == "https://www.example.com" {
                    (
                        StatusCode::OK,
                        Json(json!({"record":{"metrics":{
                            "largest_contentful_paint":{"percentiles":{"p75":2200}},
                            "cumulative_layout_shift":{"percentiles":{"p75":"0.035"}}
                        }}})),
                    )
                } else {
                    (StatusCode::BAD_REQUEST, Json(json!({})))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, fixture).await });
        let crux = Crux {
            client: Client::new(),
            key: "fixture".into(),
        };
        let lines = crux
            .query_fields(
                &endpoint,
                page.as_str(),
                &page.origin().ascii_serialization(),
            )
            .await;
        server.abort();
        assert_eq!(
            lines,
            [
                "Metrics (field / real users):",
                "  - LCP: 1298 ms (scope: url)",
                "  - CLS: 0.04 (scope: origin)",
            ]
        );
    }
}
