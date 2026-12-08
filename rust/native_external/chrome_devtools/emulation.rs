use std::sync::LazyLock;

use regex::Regex;
use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    chrome::Connection,
    tools::{ToolError, ToolResult},
};

type Headers = Map<String, Value>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Args {
    pub(super) page_id: f64,
    network_conditions: Option<Network>,
    cpu_throttling_rate: Option<f64>,
    geolocation: Option<String>,
    user_agent: Option<String>,
    color_scheme: Option<String>,
    forced_colors: Option<String>,
    prefers_contrast: Option<String>,
    prefers_reduced_motion: Option<String>,
    viewport: Option<String>,
    extra_http_headers: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
enum Network {
    Offline,
    #[serde(rename = "Slow 3G")]
    Slow3g,
    #[serde(rename = "Fast 3G")]
    Fast3g,
    #[serde(rename = "Slow 4G")]
    Slow4g,
    #[serde(rename = "Fast 4G")]
    Fast4g,
}

#[derive(Clone, Copy)]
struct Viewport {
    width: u32,
    height: u32,
    scale: f64,
    mobile: bool,
    touch: bool,
    landscape: bool,
}

pub(super) struct Settings {
    network: Option<Network>,
    cpu: f64,
    coordinates: Option<(f64, f64)>,
    user_agent: String,
    media: Vec<Value>,
    viewport: Option<Viewport>,
    headers: Option<Headers>,
}

pub(super) struct State {
    session: String,
    settings: Option<Settings>,
}

impl Args {
    pub(super) fn validate(self) -> ToolResult<Settings> {
        let cpu = self.cpu_throttling_rate.unwrap_or(1.0);
        if !(1.0..=20.0).contains(&cpu) {
            return Err(ToolError::invalid(
                "cpuThrottlingRate must be between 1 and 20",
            ));
        }
        let mut media = Vec::with_capacity(4);
        for (name, value, allowed) in [
            (
                "prefers-color-scheme",
                self.color_scheme.as_deref(),
                &["dark", "light"][..],
            ),
            (
                "forced-colors",
                self.forced_colors.as_deref(),
                &["active", "none"],
            ),
            (
                "prefers-contrast",
                self.prefers_contrast.as_deref(),
                &["more", "less", "custom", "no-preference"],
            ),
            (
                "prefers-reduced-motion",
                self.prefers_reduced_motion.as_deref(),
                &["reduce", "no-preference"],
            ),
        ] {
            let value = match value {
                None | Some("auto") => "",
                Some(value) if allowed.contains(&value) => value,
                Some(_) => return Err(ToolError::invalid(format!("Invalid value for {name}"))),
            };
            media.push(json!({"name":name,"value":value}));
        }
        Ok(Settings {
            network: self.network_conditions,
            cpu,
            coordinates: self
                .geolocation
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(coordinates)
                .transpose()?,
            user_agent: self.user_agent.unwrap_or_default(),
            media,
            viewport: self
                .viewport
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(Viewport::parse)
                .transpose()?,
            headers: self
                .extra_http_headers
                .as_deref()
                .map(headers)
                .transpose()?,
        })
    }
}

impl State {
    pub(super) async fn attach(connection: &mut Connection, target: &str) -> ToolResult<Self> {
        let session = connection.attach(target).await?;
        if let Err(error) = connection
            .send("Network.enable", json!({}), Some(&session))
            .await
        {
            let _ = connection.detach(&session).await;
            return Err(error);
        }
        Ok(Self {
            session,
            settings: None,
        })
    }

    pub(super) async fn detach(self, connection: &mut Connection) -> ToolResult<()> {
        connection.detach(&self.session).await
    }

    pub(super) async fn configure(
        &mut self,
        connection: &mut Connection,
        mut settings: Settings,
    ) -> ToolResult<bool> {
        let previous = self.settings.as_ref();
        let previous_mode = previous
            .and_then(|value| value.viewport)
            .map_or((false, false), Viewport::mode);
        let new_mode = settings.viewport.map_or((false, false), Viewport::mode);
        let result = settings.apply(connection, &self.session).await;
        if let Err(error) = result {
            if let Some(previous) = previous {
                let _ = previous.apply(connection, &self.session).await;
            }
            return Err(error);
        }
        if settings.headers.is_none() {
            let previous = self
                .settings
                .as_mut()
                .and_then(|previous| previous.headers.take());
            settings.headers = Some(previous.unwrap_or_default());
        }
        self.settings = Some(settings);
        Ok(previous_mode != new_mode)
    }
}

impl Settings {
    async fn apply(&self, connection: &mut Connection, session: &str) -> ToolResult<()> {
        let (offline, download, upload, latency) = match self.network {
            None => (false, -1.0, -1.0, 0.0),
            Some(Network::Offline) => (true, 0.0, 0.0, 0.0),
            Some(Network::Slow3g) => (false, 50_000.0, 50_000.0, 2000.0),
            Some(Network::Fast3g | Network::Slow4g) => (false, 180_000.0, 84_375.0, 562.5),
            Some(Network::Fast4g) => (false, 1_012_500.0, 168_750.0, 165.0),
        };
        let network = json!({"offline":offline,"latency":latency,
            "downloadThroughput":download,"uploadThroughput":upload});
        connection
            .send(
                "Network.overrideNetworkState",
                network.clone(),
                Some(session),
            )
            .await?;
        let mut rule = network;
        rule["urlPattern"] = json!("");
        rule.as_object_mut()
            .expect("network settings")
            .remove("offline");
        connection
            .send(
                "Network.emulateNetworkConditionsByRule",
                json!({"offline":offline,"matchedNetworkConditions":[rule]}),
                Some(session),
            )
            .await?;
        connection
            .send(
                "Emulation.setCPUThrottlingRate",
                json!({"rate":self.cpu}),
                Some(session),
            )
            .await?;
        if let Some((latitude, longitude)) = self.coordinates {
            connection
                .send(
                    "Emulation.setGeolocationOverride",
                    json!({"latitude":latitude,"longitude":longitude,"accuracy":0}),
                    Some(session),
                )
                .await?;
        } else {
            connection
                .send(
                    "Emulation.clearGeolocationOverride",
                    json!({}),
                    Some(session),
                )
                .await?;
        }
        connection
            .send(
                "Network.setUserAgentOverride",
                json!({"userAgent":self.user_agent}),
                Some(session),
            )
            .await?;
        connection
            .send(
                "Emulation.setEmulatedMedia",
                json!({"features":self.media}),
                Some(session),
            )
            .await?;
        if let Some(headers) = &self.headers {
            connection
                .send(
                    "Network.setExtraHTTPHeaders",
                    json!({"headers":headers}),
                    Some(session),
                )
                .await?;
        }
        if let Some(view) = self.viewport {
            let (angle, orientation) = if view.landscape {
                (90, "landscapePrimary")
            } else {
                (0, "portraitPrimary")
            };
            connection
                .send(
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width":view.width, "height":view.height, "deviceScaleFactor":view.scale,
                        "mobile":view.mobile, "screenOrientation":{"angle":angle,"type":orientation}
                    }),
                    Some(session),
                )
                .await?;
        } else {
            connection
                .send(
                    "Emulation.clearDeviceMetricsOverride",
                    json!({}),
                    Some(session),
                )
                .await?;
        }
        connection
            .send(
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled":self.viewport.is_some_and(|view| view.touch)}),
                Some(session),
            )
            .await?;
        Ok(())
    }
}

impl Viewport {
    fn parse(text: &str) -> ToolResult<Self> {
        let mut parts = text.split(',');
        let dimensions: Vec<_> = parts.next().unwrap_or_default().split('x').collect();
        let parse_dimension = |number: &str| {
            number
                .parse::<u32>()
                .ok()
                .filter(|number| (1..=10_000_000).contains(number))
        };
        let viewport = || {
            Some(Self {
                width: parse_dimension(dimensions.first()?)?,
                height: parse_dimension(dimensions.get(1)?)?,
                scale: match dimensions.get(2) {
                    Some(scale) => decimal(scale).filter(|&scale| scale > 0.0)?,
                    None => 1.0,
                },
                mobile: false,
                touch: false,
                landscape: false,
            })
        };
        let mut viewport = viewport()
            .filter(|_| dimensions.len() <= 3)
            .ok_or_else(|| {
                ToolError::invalid(
                    "Expected positive viewport dimensions width x height x devicePixelRatio",
                )
            })?;
        for tag in parts {
            match tag {
                "mobile" => viewport.mobile = true,
                "touch" => viewport.touch = true,
                "landscape" => viewport.landscape = true,
                _ => {
                    return Err(ToolError::invalid(
                        "Viewport flags must be mobile, touch, or landscape",
                    ));
                }
            }
        }
        Ok(viewport)
    }

    fn mode(self) -> (bool, bool) {
        (self.mobile, self.touch)
    }
}

fn coordinates(text: &str) -> ToolResult<(f64, f64)> {
    text.split_once(',')
        .and_then(|(latitude, longitude)| Some((decimal(latitude)?, decimal(longitude)?)))
        .filter(|(latitude, longitude)| {
            (-90.0..=90.0).contains(latitude) && (-180.0..=180.0).contains(longitude)
        })
        .ok_or_else(|| {
            ToolError::invalid("Expected geolocation latitude [-90,90], longitude [-180,180]")
        })
}

fn decimal(text: &str) -> Option<f64> {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[+-]?[0-9]+(\.[0-9]+)?$").expect("valid regex"));
    if !NUMBER.is_match(text) {
        return None;
    }
    text.parse::<f64>().ok().filter(|number| number.is_finite())
}

fn headers(text: &str) -> ToolResult<Headers> {
    if text.is_empty() {
        return Ok(Headers::new());
    }
    let header_map = serde_json::from_str::<Headers>(text).map_err(|_| {
        ToolError::invalid("Extra HTTP headers must be a JSON object with string values")
    })?;
    let mut normalized = Headers::new();
    for (name, value) in header_map {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ToolError::invalid("Invalid extra HTTP header name"))?;
        value
            .as_str()
            .and_then(|text| HeaderValue::from_str(text).ok())
            .ok_or_else(|| ToolError::invalid("Invalid extra HTTP header value"))?;
        normalized.insert(name.to_string(), value);
    }
    Ok(normalized)
}
