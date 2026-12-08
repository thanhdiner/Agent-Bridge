use std::{
    io,
    net::IpAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use encoding_rs::Encoding;
use ipnet::IpNet;
use reqwest::{
    Client, Response, StatusCode,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{ACCEPT_ENCODING, CONTENT_TYPE, LOCATION},
};
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde::Deserialize;
use url::{Host, Url};

const MAX_BODY: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const AGENT: &str = "ModelContextProtocol";

#[derive(Deserialize)]
struct FetchArgs {
    url: String,
    #[serde(default = "default_length")]
    max_length: usize,
    #[serde(default)]
    start_index: usize,
    #[serde(default)]
    raw: bool,
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}

const fn default_length() -> usize {
    5000
}
const fn default_timeout() -> u64 {
    30_000
}

pub async fn call(args: JsonObject) -> Result<CallToolResult, ErrorData> {
    let args: FetchArgs = super::args(args)?;
    if !(1..=999_999).contains(&args.max_length) || !(100..=600_000).contains(&args.timeout_ms) {
        return Err(ErrorData::invalid_params(
            "max_length or timeout_ms is outside the supported range",
            None,
        ));
    }
    let url =
        Url::parse(&args.url).map_err(|_| ErrorData::invalid_params("Invalid fetch URL", None))?;
    match fetch(&url, &args).await {
        Ok(content) => Ok(CallToolResult::success(vec![ContentBlock::text(content)])),
        Err(error) => Ok(super::failure(format!("{error:#}"))),
    }
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|address| !is_public(address.ip())) {
                return Err(
                    io::Error::other("The host must resolve only to public addresses").into(),
                );
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn check_url(url: &Url) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Fetch only accepts HTTP or HTTPS URLs"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Fetch URLs cannot contain credentials"
    );
    match url.host().context("Fetch requires a host")? {
        Host::Domain(_) => Ok(()),
        Host::Ipv4(ip) => ensure_public(ip.into()),
        Host::Ipv6(ip) => ensure_public(ip.into()),
    }
}

fn ensure_public(ip: IpAddr) -> Result<()> {
    ensure!(is_public(ip), "Fetch refused a non-public address");
    Ok(())
}

pub(super) fn is_public(ip: IpAddr) -> bool {
    static NON_PUBLIC: OnceLock<Vec<IpNet>> = OnceLock::new();
    let ranges = NON_PUBLIC.get_or_init(|| {
        [
            "0.0.0.0/8",
            "10.0.0.0/8",
            "100.64.0.0/10",
            "127.0.0.0/8",
            "169.254.0.0/16",
            "172.16.0.0/12",
            "192.0.0.0/24",
            "192.0.2.0/24",
            "192.88.99.0/24",
            "192.168.0.0/16",
            "198.18.0.0/15",
            "198.51.100.0/24",
            "203.0.113.0/24",
            "224.0.0.0/3",
            "2001::/23",
            "2001:db8::/32",
            "2002::/16",
            "3fff::/20",
        ]
        .into_iter()
        .map(|value| value.parse().expect("public IP exclusions"))
        .collect()
    });
    let ip = match ip {
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => IpAddr::V4(mapped),
            None if ip.segments()[0] & 0xe000 != 0x2000 => return false,
            None => IpAddr::V6(ip),
        },
        ip => ip,
    };
    !ranges.iter().any(|range| range.contains(&ip))
}

async fn fetch(original: &Url, args: &FetchArgs) -> Result<String> {
    check_url(original)?;
    let timeout = Duration::from_millis(args.timeout_ms);
    // Resolve names only once per connection, validate the returned addresses before use,
    // and avoid implicit proxy resolution that could sidestep those checks.
    let client = Client::builder()
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .user_agent("ModelContextProtocol/1.0 (Autonomous; AgentBridge)")
        .build()?;
    let mut url = original.clone();
    let mut robots = std::collections::HashMap::new();
    for hop in 0..=MAX_REDIRECTS {
        check_url(&url)?;
        let origin = url.origin();
        if !robots.contains_key(&origin) {
            let rules = robots_for(&client, &url)
                .await
                .context("Reading robots.txt")?;
            robots.insert(origin.clone(), rules);
        }
        ensure!(
            allows(&robots[&origin], &url),
            "Fetch is disallowed by robots.txt"
        );
        let response = request(&client, &url).await?;
        if let Some(next) = redirect(&response, &url, hop)? {
            url = next;
            continue;
        }
        ensure!(
            response.status().is_success(),
            "Fetch returned HTTP {}",
            response.status()
        );
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let (body, clipped) = read_body(response).await?;
        let text = decode(&body, &content_type);
        let content = if !args.raw && is_html(&content_type, &text) {
            tokio::task::spawn_blocking(move || markdown(&text)).await??
        } else {
            text
        };
        let (page, more) = paginate(&content, args.start_index, args.max_length);
        let mut result = format!("Contents of {original}:\n{page}");
        if let Some(next) = more {
            result.push_str(&format!("\n\n<error>Content truncated. Call the fetch tool with a start_index of {next} to get more content.</error>"));
        } else if clipped {
            result.push_str("\n\n<error>The response exceeded the 5 MiB read limit.</error>");
        }
        return Ok(result);
    }
    bail!("Too many fetch redirects")
}

async fn request(client: &Client, url: &Url) -> Result<Response> {
    check_url(url)?;
    client
        .get(url.clone())
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .context("Sending the public HTTP request")
}

fn redirect(response: &Response, url: &Url, hop: usize) -> Result<Option<Url>> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    ensure!(hop < MAX_REDIRECTS, "Too many HTTP redirects");
    let location = response
        .headers()
        .get(LOCATION)
        .context("Missing redirect location")?
        .to_str()?;
    let target = url.join(location).context("Invalid redirect location")?;
    check_url(&target)?;
    Ok(Some(target))
}

async fn robots_for(client: &Client, page: &Url) -> Result<String> {
    let mut url = page.join("/robots.txt")?;
    for hop in 0..=MAX_REDIRECTS {
        let response = request(client, &url).await?;
        if let Some(next) = redirect(&response, &url, hop)? {
            url = next;
            continue;
        }
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                bail!("robots.txt access was refused")
            }
            status if status.is_client_error() => return Ok(String::new()),
            status if status.is_success() => {
                let (bytes, clipped) = read_body(response).await?;
                ensure!(!clipped, "robots.txt exceeded the read limit");
                return Ok(String::from_utf8_lossy(&bytes).into_owned());
            }
            status => bail!("robots.txt returned HTTP {status}"),
        }
    }
    bail!("Too many robots.txt redirects")
}

fn allows(rules: &str, url: &Url) -> bool {
    robotstxt::DefaultMatcher::default().one_agent_allowed_by_robots(rules, AGENT, url.as_str())
}

async fn read_body(mut response: Response) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Reading HTTP response body")?
    {
        let remaining = MAX_BODY - bytes.len();
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            return Ok((bytes, true));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, false))
}

fn decode(bytes: &[u8], content_type: &str) -> String {
    let charset = content_type
        .split(';')
        .skip(1)
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| key.eq_ignore_ascii_case("charset"))
        .map(|(_, value)| value.trim().trim_matches('"'));
    let encoding = Encoding::for_bom(bytes)
        .map(|(encoding, _)| encoding)
        .or_else(|| charset.and_then(|name| Encoding::for_label(name.as_bytes())))
        .unwrap_or(encoding_rs::UTF_8);
    encoding.decode(bytes).0.into_owned()
}

fn is_html(content_type: &str, text: &str) -> bool {
    let start = text.trim_start().as_bytes();
    content_type.split(';').next().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "text/html" | "application/xhtml+xml"
        )
    }) || [b"<!doctype html".as_slice(), b"<html".as_slice()]
        .iter()
        .any(|tag| {
            start
                .get(..tag.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(tag))
        })
}

fn markdown(text: &str) -> io::Result<String> {
    htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "head", "nav", "footer", "iframe"])
        .build()
        .convert(text)
}

fn paginate(text: &str, start: usize, limit: usize) -> (String, Option<usize>) {
    let Some((offset, _)) = text.char_indices().nth(start) else {
        return ("<error>No more content available.</error>".to_owned(), None);
    };
    let remainder = &text[offset..];
    match remainder.char_indices().nth(limit) {
        Some((end, _)) => (remainder[..end].to_owned(), Some(start + limit)),
        None => (remainder.to_owned(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn private_and_non_web_destinations_are_rejected() {
        for address in [
            "127.1",
            "10.0.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "224.1.1.1",
            "[::]",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[64:ff9b::a9fe:a9fe]",
            "[fc00::1]",
            "[3fff::1]",
        ] {
            assert!(
                check_url(&Url::parse(&format!("http://{address}/")).unwrap()).is_err(),
                "{address}"
            );
        }
        for address in [
            "file:///C:/test",
            "ftp://example.com/",
            "https://someone@example.com/",
        ] {
            assert!(
                check_url(&Url::parse(address).unwrap()).is_err(),
                "{address}"
            );
        }
        for address in [
            "https://8.8.8.8/",
            "https://[2606:4700:4700::1111]/",
            "https://example.com/",
        ] {
            assert!(
                check_url(&Url::parse(address).unwrap()).is_ok(),
                "{address}"
            );
        }
    }

    #[test]
    fn robots_markdown_charset_and_unicode_offsets() -> Result<()> {
        let rules = "User-agent: *\nDisallow: /private\nAllow: /private/help\n";
        assert!(!allows(
            rules,
            &Url::parse("https://example.com/private/data")?
        ));
        assert!(allows(
            rules,
            &Url::parse("https://example.com/private/help")?
        ));
        let html = "<!doctype html><html><body><nav>menu</nav><h1>Page</h1><p>A &amp; B</p><script>hidden()</script></body></html>";
        assert!(is_html("text/plain", html));
        let output = markdown(html)?;
        assert!(
            output.contains("# Page")
                && ["A & B", r"A \& B", "A &amp; B"]
                    .iter()
                    .any(|text| output.contains(text)),
            "Unexpected Markdown: {output:?}"
        );
        assert!(!output.contains("menu") && !output.contains("hidden()"));
        assert_eq!(
            decode(b"caf\xe9", "text/plain; charset=windows-1252"),
            "café"
        );
        assert_eq!(paginate("a🪟ếb", 1, 2), ("🪟ế".into(), Some(3)));
        assert_eq!(paginate("a🪟ếb", 3, 1), ("b".into(), None));
        assert!(paginate("a🪟ếb", 4, 1).0.contains("No more content"));
        Ok(())
    }

    async fn fixture_response(headers: &str, size: usize) -> Result<Response> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = format!("http://{}", listener.local_addr()?);
        let headers = headers.to_owned();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(headers.as_bytes()).await;
            let _ = stream.write_all(&vec![b'x'; size]).await;
        });
        Ok(Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .get(target)
            .send()
            .await?)
    }

    #[tokio::test]
    async fn rejects_redirect_into_private_network_and_caps_the_body() -> Result<()> {
        let response = fixture_response(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\nContent-Length: 0\r\n\r\n",
            0,
        )
        .await?;
        assert!(redirect(&response, &Url::parse("https://example.com")?, 0).is_err());
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        let response = fixture_response(&head, MAX_BODY + 1).await?;
        let (body, truncated) = read_body(response).await?;
        assert!(truncated);
        assert_eq!(body.len(), MAX_BODY);
        let bad = json!({"url":"https://example.com","max_length":0});
        assert!(call(bad.as_object().unwrap().clone()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires network access to the HTTPBingo test service"]
    async fn reads_a_public_page_through_the_native_provider() -> Result<()> {
        let result = call(
            json!({"url":"https://httpbingo.org/html", "max_length":5000})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await?;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert!(
            result.content.iter().any(|content| {
                content
                    .as_text()
                    .is_some_and(|text| text.text.contains("Herman Melville"))
            }),
            "{result:?}"
        );
        let denied = call(
            json!({"url":"https://httpbingo.org/deny"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await?;
        assert_eq!(denied.is_error, Some(true));
        assert!(
            denied.content.iter().any(|content| content
                .as_text()
                .is_some_and(|text| text.text.contains("disallowed by robots.txt"))),
            "{denied:?}"
        );
        Ok(())
    }
}
