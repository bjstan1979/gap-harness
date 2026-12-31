//! Native in-process web tools (`web_fetch` and `web_search`) built directly on
//! the existing `reqwest` HTTP/2 connection pool (zero shell/CLI startup).

use anyhow::{Context, Result, bail, ensure};
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RAW_FETCH_BYTES: usize = 512 * 1024;
const DEFAULT_MAX_CHARS: usize = 24_000;
const HARD_MAX_CHARS: usize = 60_000;
const DEFAULT_SEARCH_RESULTS: usize = 5;
const MAX_SEARCH_RESULTS: usize = 10;
const MAX_CONCURRENT_QUERIES: usize = 4;

fn shared_http_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<std::result::Result<reqwest::Client, String>> = OnceLock::new();
    let res = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("gap-harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())
    });
    match res {
        Ok(client) => Ok(client),
        Err(msg) => bail!("Cannot initialize HTTP client: {msg}"),
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a != 0
                && a < 224
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (198, 18..=19, _) | (192, 0, 0) | (192, 88, 99)
                )
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            a & 0xe000 == 0x2000
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

struct PublicDns;
impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| public_ip(a.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "No public address for web_fetch",
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

// Use the same environment matcher as reqwest. Only the proxy connection
// may resolve to a private address. Re-select the route on every redirect.
struct FetchClients {
    routes: hyper_util::client::proxy::matcher::Matcher,
    direct: reqwest::Client,
    proxied: reqwest::Client,
}

fn fetch_clients() -> Result<&'static FetchClients> {
    static CLIENTS: OnceLock<std::result::Result<FetchClients, String>> = OnceLock::new();
    CLIENTS
        .get_or_init(|| {
            let builder = || {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .user_agent(concat!("gap-harness/", env!("CARGO_PKG_VERSION")))
            };
            Ok(FetchClients {
                routes: hyper_util::client::proxy::matcher::Matcher::from_env(),
                direct: builder()
                    .no_proxy()
                    .dns_resolver(std::sync::Arc::new(PublicDns))
                    .build()
                    .map_err(|e| e.to_string())?,
                proxied: builder().build().map_err(|e| e.to_string())?,
            })
        })
        .as_ref()
        .map_err(|msg| anyhow::anyhow!("Cannot initialize HTTP client: {msg}"))
}

fn validate_public_http_url(raw: &str) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "url cannot be empty");
    let url = reqwest::Url::parse(trimmed).with_context(|| format!("Invalid URL: {trimmed}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Only http:// and https:// URLs are allowed (got '{}')",
        url.scheme()
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "URL credentials are not allowed"
    );
    let host = url
        .host_str()
        .context("URL must include a host")?
        .to_ascii_lowercase();
    let host_unbracketed = host
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host_unbracketed == "localhost"
        || host_unbracketed.ends_with(".localhost")
        || host_unbracketed.ends_with(".local")
        || host_unbracketed == "0.0.0.0"
    {
        bail!("Refusing to fetch local or private host: {host}");
    }
    if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        if !public_ip(ip) {
            bail!("Refusing to fetch private/loopback IP: {ip}");
        }
    }
    Ok(url)
}

/// Fetch a web page over HTTP/2 and return cleaned plain text.
pub async fn exec_web_fetch(args: &Value) -> Result<String> {
    let raw_url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("web_fetch requires a non-empty 'url'")?;
    let url = validate_public_http_url(raw_url)?;
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(HARD_MAX_CHARS))
        .unwrap_or(DEFAULT_MAX_CHARS);

    let clients = fetch_clients()?;
    let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
    let mut url = url;
    let mut redirects = 0;
    let mut resp = loop {
        let mut request_url = url.clone();
        request_url.set_fragment(None);
        let uri = request_url
            .as_str()
            .parse()
            .context("Invalid request URI")?;
        let client = if clients.routes.intercept(&uri).is_some() {
            // The proxy resolves independently. Reject locally private or mixed answers too.
            if let Some(host) = request_url.domain() {
                let mut addresses =
                    tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, 0)))
                        .await??
                        .peekable();
                ensure!(
                    addresses.peek().is_some() && addresses.all(|a| public_ip(a.ip())),
                    "Non-public web_fetch destination"
                );
            }
            &clients.proxied
        } else {
            &clients.direct
        };
        let response = client.get(request_url)
            .timeout(deadline.checked_duration_since(tokio::time::Instant::now()).context("Fetch timed out")?)
            .header(reqwest::header::ACCEPT,
                "text/markdown, text/plain;q=0.9, text/html;q=0.8, application/json;q=0.7, */*;q=0.5")
            .send().await.with_context(|| format!("Failed to fetch {url}"))?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            break response;
        }
        ensure!(redirects < 5, "Too many web_fetch redirects");
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .context("Missing redirect location")?
            .to_str()?;
        url = validate_public_http_url(url.join(location)?.as_str())?;
        redirects += 1;
    };

    let status = resp.status();
    let final_url = resp.url().clone();
    if !status.is_success() {
        bail!("HTTP {status} fetching {final_url}");
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut byte_truncated = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("Error reading response body from {final_url}"))?
    {
        let remaining = MAX_RAW_FETCH_BYTES.saturating_sub(raw_bytes.len());
        if remaining == 0 {
            byte_truncated = true;
            break;
        }
        if chunk.len() > remaining {
            raw_bytes.extend_from_slice(&chunk[..remaining]);
            byte_truncated = true;
            break;
        }
        raw_bytes.extend_from_slice(&chunk);
    }

    let (raw_text, encoding_note) = decode_web_bytes(&raw_bytes, &content_type);
    let cleaned = if content_type.contains("html")
        || (content_type.is_empty() && looks_like_html(&raw_text))
    {
        html_to_plain_text(&raw_text)
    } else {
        raw_text
    };

    let mut out = String::new();
    out.push_str(&format!("URL: {final_url}\n"));
    if !content_type.is_empty() {
        out.push_str(&format!("Content-Type: {content_type}\n"));
    }
    if let Some(note) = encoding_note {
        out.push_str(&format!("Encoding: {note}\n"));
    }
    out.push('\n');

    let total_chars = cleaned.chars().count();
    if total_chars > max_chars {
        let kept: String = cleaned.chars().take(max_chars).collect();
        out.push_str(&kept);
        out.push_str(&format!(
            "\n\n[truncated: showed {max_chars} of {total_chars} chars]"
        ));
    } else {
        out.push_str(&cleaned);
    }
    if byte_truncated {
        out.push_str(&format!(
            "\n[raw body capped at {} KiB]",
            MAX_RAW_FETCH_BYTES / 1024
        ));
    }
    Ok(out)
}

/// Resolve Tavily API key with priority:
/// 1. `~/.gap-harness/connections.json` (enabled Tavily MCP entry)
/// 2. `GAP_WEB_SEARCH_KEY`
/// 3. `TAVILY_API_KEY`
pub fn resolve_web_search_key() -> Option<String> {
    search_credential().map(|(_, key)| key)
}

pub(crate) fn search_key_source() -> Option<&'static str> {
    search_credential().map(|(source, _)| source)
}

fn search_credential() -> Option<(&'static str, String)> {
    if let Some(key) = crate::agent::mcp_hub::tavily_key_from_connections() {
        return Some(("connections", key));
    }
    ["GAP_WEB_SEARCH_KEY", "TAVILY_API_KEY"]
        .into_iter()
        .find_map(|name| {
            let value = std::env::var(name).ok()?;
            crate::config::trimmed(Some(&value)).map(|key| (name, key.to_owned()))
        })
}

pub fn has_web_search_key() -> bool {
    resolve_web_search_key().is_some()
}

/// Run 1..4 concurrent web search queries via Tavily-compatible HTTP API.
pub async fn exec_web_search(args: &Value) -> Result<String> {
    let mut queries: Vec<String> = Vec::new();
    if let Some(arr) = args.get("queries").and_then(Value::as_array) {
        for q in arr {
            if let Some(s) = q.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    queries.push(trimmed.to_owned());
                }
            }
        }
    }
    if queries.is_empty()
        && let Some(single) = args.get("query").and_then(Value::as_str)
    {
        let trimmed = single.trim();
        if !trimmed.is_empty() {
            queries.push(trimmed.to_owned());
        }
    }
    ensure!(
        !queries.is_empty(),
        "web_search requires 'queries' (1..4 strings) or 'query'"
    );
    let dropped_queries: Vec<String> = if queries.len() > MAX_CONCURRENT_QUERIES {
        queries.split_off(MAX_CONCURRENT_QUERIES)
    } else {
        Vec::new()
    };

    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(MAX_SEARCH_RESULTS))
        .unwrap_or(DEFAULT_SEARCH_RESULTS);
    let raw_topic = args
        .get("topic")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (topic, topic_fallback_note) = match raw_topic {
        None => ("general".to_owned(), None),
        Some(t @ ("general" | "news")) => (t.to_owned(), None),
        Some(other) => (
            "general".to_owned(),
            Some(format!(
                "[Note: unsupported topic '{other}' fell back to 'general'; supported: general, news]"
            )),
        ),
    };

    let Some(api_key) = resolve_web_search_key() else {
        bail!(
            "web_search requires a Tavily key in ~/.gap-harness/connections.json, GAP_WEB_SEARCH_KEY, or TAVILY_API_KEY."
        );
    };
    let endpoint = std::env::var("GAP_WEB_SEARCH_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.tavily.com/search".to_owned());

    let client = shared_http_client()?;
    let mut pending: FuturesUnordered<_> = queries
        .into_iter()
        .enumerate()
        .map(|(idx, q)| {
            let api_key = api_key.clone();
            let endpoint = endpoint.clone();
            let topic = topic.clone();
            async move {
                let res =
                    run_single_tavily_query(client, &endpoint, &api_key, &q, max_results, &topic)
                        .await;
                (idx, q, res)
            }
        })
        .collect();

    let mut ordered: Vec<(usize, String, Result<String>)> = Vec::new();
    while let Some(item) = pending.next().await {
        ordered.push(item);
    }
    ordered.sort_by_key(|(idx, _, _)| *idx);

    let mut notices: Vec<String> = Vec::new();
    if !dropped_queries.is_empty() {
        notices.push(format!(
            "[Note: max {MAX_CONCURRENT_QUERIES} queries per call; {} query(ies) omitted: {}]",
            dropped_queries.len(),
            dropped_queries.join(", ")
        ));
    }
    if let Some(note) = topic_fallback_note {
        notices.push(note);
    }

    let mut sections = Vec::with_capacity(ordered.len() + notices.len());
    sections.extend(notices);
    let mut any_ok = false;
    for (_, q, res) in ordered {
        match res {
            Ok(body) => {
                any_ok = true;
                sections.push(format!("### Query: {q}\n{body}"));
            }
            Err(err) => {
                sections.push(format!("### Query: {q}\nError: {err:#}"));
            }
        }
    }
    if !any_ok {
        bail!("{}", sections.join("\n\n"));
    }
    Ok(sections.join("\n\n"))
}

async fn run_single_tavily_query(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    query: &str,
    max_results: usize,
    topic: &str,
) -> Result<String> {
    let payload = json!({
        "api_key": api_key,
        "query": query,
        "max_results": max_results,
        "topic": topic,
        "include_answer": false,
        "include_raw_content": false,
    });
    let resp = client
        .post(endpoint)
        .timeout(SEARCH_TIMEOUT)
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("Search request failed for '{query}'"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let preview: String = body.chars().take(240).collect();
        bail!("Search API returned HTTP {status}: {preview}");
    }
    let data: Value = resp.json().await.context("Invalid JSON from search API")?;
    let Some(results) = data.get("results").and_then(Value::as_array) else {
        return Ok("(no results)".into());
    };
    if results.is_empty() {
        return Ok("(no results)".into());
    }
    let mut lines = Vec::new();
    for (i, item) in results.iter().enumerate() {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("(untitled)")
            .trim();
        let url = item.get("url").and_then(Value::as_str).unwrap_or("").trim();
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let snippet = format_search_snippet(content, 500);
        lines.push(format!("{}. {title}\n   URL: {url}\n   {snippet}", i + 1));
    }
    Ok(lines.join("\n"))
}

fn format_search_snippet(content: &str, max_chars: usize) -> String {
    let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{kept}... [truncated]")
    } else {
        kept
    }
}

fn extract_header_charset(content_type: &str) -> Option<&str> {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("charset=")
            .or_else(|| trimmed.strip_prefix("CHARSET="))
        {
            let label = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !label.is_empty() {
                return Some(label);
            }
        }
    }
    None
}

fn sniff_html_meta_charset(raw_bytes: &[u8]) -> Option<String> {
    let head = &raw_bytes[..raw_bytes.len().min(4096)];
    let ascii = String::from_utf8_lossy(head);
    let lower = ascii.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("charset") {
        let pos = search_from + rel + "charset".len();
        let prefix = &lower[..pos - "charset".len()];
        if !prefix.rsplit_once("<meta").is_some_and(|(_, attrs)| {
            attrs.starts_with(char::is_whitespace) && !attrs.contains(['<', '>'])
        }) {
            search_from = pos;
            continue;
        }
        let after = lower[pos..].trim_start();
        if let Some(after_eq) = after.strip_prefix('=') {
            let trimmed = after_eq.trim_start();
            let (quote, rest) = if let Some(r) = trimmed.strip_prefix('"') {
                (Some('"'), r)
            } else if let Some(r) = trimmed.strip_prefix('\'') {
                (Some('\''), r)
            } else {
                (None, trimmed)
            };
            let label: String = rest
                .chars()
                .take_while(|&c| match quote {
                    Some(q) => c != q && c != ';' && c != '>',
                    None => c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'),
                })
                .collect();
            let label = label.trim();
            if !label.is_empty() {
                return Some(label.to_owned());
            }
        }
        search_from = pos;
    }
    None
}

pub(crate) fn decode_web_bytes(raw_bytes: &[u8], content_type: &str) -> (String, Option<String>) {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(raw_bytes) {
        let (cow, had_errors) = enc.decode_without_bom_handling(&raw_bytes[bom_len..]);
        let note = if had_errors {
            Some(format!(
                "{} (BOM; some invalid bytes were replaced)",
                enc.name()
            ))
        } else if enc != encoding_rs::UTF_8 {
            Some(format!("{} (BOM)", enc.name()))
        } else {
            None
        };
        return (cow.into_owned(), note);
    }

    let declared_label = extract_header_charset(content_type)
        .map(str::to_owned)
        .or_else(|| {
            (content_type.is_empty() || content_type.to_ascii_lowercase().contains("html"))
                .then(|| sniff_html_meta_charset(raw_bytes))
                .flatten()
        });

    if let Some(label) = declared_label.as_deref()
        && let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes())
    {
        let (cow, _, had_errors) = enc.decode(raw_bytes);
        let note = if had_errors {
            Some(format!("{} (some invalid bytes were replaced)", enc.name()))
        } else if enc != encoding_rs::UTF_8 {
            Some(enc.name().to_owned())
        } else {
            None
        };
        return (cow.into_owned(), note);
    }

    match std::str::from_utf8(raw_bytes) {
        Ok(s) => (s.to_owned(), None),
        Err(_) => {
            let (cow, _, had_errors) = encoding_rs::UTF_8.decode(raw_bytes);
            let note = if had_errors {
                Some("UTF-8 fallback (invalid non-UTF-8 bytes were replaced)".to_owned())
            } else {
                None
            };
            (cow.into_owned(), note)
        }
    }
}

/// Whether `<` at `i` can begin markup. Otherwise it is text, as in `a < b`.
fn starts_markup(bytes: &[u8], i: usize) -> bool {
    bytes
        .get(i + 1)
        .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!' | b'?'))
}

/// Finds the end of tags in linear time over a whole page.
///
/// A search that fails has read up to the end of the page. Two searches that
/// are outside quotes at the same byte continue alike, so remembering where the
/// failed ones were lets the next ones stop there. Without that, 512 KiB of
/// `<a` keep a thread busy for about a minute.
#[derive(Default)]
struct TagScanner {
    hopeless: Vec<bool>,
}

impl TagScanner {
    fn close(&mut self, bytes: &[u8], start: usize) -> Option<usize> {
        let found = self.scan(bytes, start, false);
        if found.is_none() {
            self.hopeless.resize(bytes.len(), false);
            self.scan(bytes, start, true);
        }
        found
    }

    fn scan(&mut self, bytes: &[u8], start: usize, mark: bool) -> Option<usize> {
        let mut quote = None;
        // A quote only delimits a value: `<a title=x don't>` ends at its `>`.
        let mut after_equals = false;
        for (idx, &b) in bytes.iter().enumerate().skip(start + 1) {
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
                continue;
            }
            if self.hopeless.get(idx) == Some(&true) {
                return None;
            }
            if mark {
                self.hopeless[idx] = true;
            }
            match b {
                b'>' => return Some(idx),
                b'"' | b'\'' if after_equals => {
                    quote = Some(b);
                    after_equals = false;
                }
                _ => after_equals = b == b'=' || (after_equals && b.is_ascii_whitespace()),
            }
        }
        None
    }
}

fn extract_href_attr(tag_body: &str) -> Option<String> {
    let bytes = tag_body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 4 < len {
        let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
        if prev_ok && bytes[i..i + 4].eq_ignore_ascii_case(b"href") {
            let mut j = i + 4;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && bytes[j] == b'=' {
                j += 1;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= len {
                    return None;
                }
                let raw = if bytes[j] == b'"' || bytes[j] == b'\'' {
                    let q = bytes[j];
                    let start = j + 1;
                    let mut end = start;
                    while end < len && bytes[end] != q {
                        end += 1;
                    }
                    &tag_body[start..end]
                } else {
                    let start = j;
                    let mut end = start;
                    while end < len && !bytes[end].is_ascii_whitespace() {
                        end += 1;
                    }
                    &tag_body[start..end]
                };
                let url = decode_basic_entities(raw.trim());
                let lower = url.to_ascii_lowercase();
                if url.is_empty()
                    || url.starts_with('#')
                    || lower.starts_with("javascript:")
                    || lower.starts_with("data:")
                    || url.len() > 512
                {
                    return None;
                }
                return Some(url);
            }
        }
        i += 1;
    }
    None
}

fn extract_attr(tag_body: &str, attr_name: &str) -> Option<String> {
    let bytes = tag_body.as_bytes();
    let name_bytes = attr_name.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i + name_bytes.len() < n {
        if bytes[i..i + name_bytes.len()].eq_ignore_ascii_case(name_bytes)
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
        {
            let mut j = i + name_bytes.len();
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < n && bytes[j] == b'=' {
                j += 1;
                while j < n && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= n {
                    return None;
                }
                let raw = if bytes[j] == b'"' || bytes[j] == b'\'' {
                    let q = bytes[j];
                    j += 1;
                    let start = j;
                    while j < n && bytes[j] != q {
                        j += 1;
                    }
                    &tag_body[start..j]
                } else {
                    let start = j;
                    while j < n && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                        j += 1;
                    }
                    &tag_body[start..j]
                };
                let val = decode_basic_entities(raw.trim());
                return (!val.is_empty()).then_some(val);
            }
        }
        i += 1;
    }
    None
}

fn looks_like_html(text: &str) -> bool {
    let head: String = text.chars().take(512).collect();
    let lower = head.to_ascii_lowercase();
    lower.contains("<!doctype html") || lower.contains("<html") || lower.contains("<body")
}

/// Appends the target after the link text it belongs to.
fn close_anchor(segments: &mut [(bool, String)], (href, seg_idx, start): (String, usize, usize)) {
    let same_segment = seg_idx + 1 == segments.len();
    let Some((_, cur)) = segments.last_mut() else {
        return;
    };
    let shown = if same_segment {
        cur.get(start..).unwrap_or_default().trim()
    } else {
        cur.as_str()
    };
    if !same_segment || (!shown.is_empty() && !shown.contains(&href)) {
        cur.push_str(&format!(" ({href})"));
    }
}

/// Lightweight HTML-to-plain-text extractor:
/// drops `<script>`, `<style>`, `<noscript>`, `<svg>` blocks, preserves `<pre>`
/// indentation, separates table cells, keeps `<a href>` links and `<img alt>`,
/// strips tags safely across quoted attributes, decodes HTML entities, and
/// flags premature termination on unclosed comments/tags.
pub(crate) fn html_to_plain_text(html: &str) -> String {
    let mut segments: Vec<(bool, String)> = vec![(false, String::with_capacity(html.len() / 2))];
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut skip_end: Option<&'static str> = None;
    // Anchors do not nest: a new one ends the one before it.
    let mut open_anchor: Option<(String, usize, usize)> = None;
    let mut tags = TagScanner::default();
    let mut pre_depth: usize = 0;
    let mut truncated_unclosed = false;

    let push_seg = |segments: &mut Vec<(bool, String)>, is_pre: bool| {
        if segments.last().is_none_or(|(p, _)| *p != is_pre) {
            segments.push((is_pre, String::new()));
        }
    };

    while i < len {
        if let Some(end_tag) = skip_end {
            let end_bytes = end_tag.as_bytes();
            if bytes[i] == b'<'
                && len - i >= end_bytes.len()
                && bytes[i..i + end_bytes.len()].eq_ignore_ascii_case(end_bytes)
            {
                if let Some(close) = html[i..].find('>') {
                    i += close + 1;
                } else {
                    truncated_unclosed = true;
                    break;
                }
                skip_end = None;
            } else {
                i += 1;
            }
            continue;
        }

        if starts_markup(bytes, i) && bytes[i] == b'<' {
            let rest = &html[i..];
            if rest.starts_with("<!--") {
                if let Some(end) = rest.find("-->") {
                    i += end + 3;
                    continue;
                } else {
                    truncated_unclosed = true;
                    break;
                }
            }
            if let Some(end) = tags.close(bytes, i) {
                let tag_body = html[i + 1..end].trim();
                let tag_name: String = tag_body
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                let is_closing = tag_body.starts_with('/');
                if !is_closing {
                    skip_end = match tag_name.as_str() {
                        "script" => Some("</script"),
                        "style" => Some("</style"),
                        "noscript" => Some("</noscript"),
                        "svg" if !tag_body.ends_with('/') => Some("</svg"),
                        _ => None,
                    };
                    if tag_name == "pre" {
                        if let Some((_, cur)) = segments.last_mut() {
                            cur.push('\n');
                        }
                        pre_depth += 1;
                        push_seg(&mut segments, true);
                    } else if tag_name == "a" {
                        if let Some(anchor) = open_anchor.take() {
                            close_anchor(&mut segments, anchor);
                        }
                        open_anchor = extract_href_attr(tag_body).map(|href| {
                            let seg_idx = segments.len().saturating_sub(1);
                            (href, seg_idx, segments[seg_idx].1.len())
                        });
                    } else if tag_name == "img"
                        && let Some(alt) = extract_attr(tag_body, "alt")
                    {
                        if let Some((_, cur)) = segments.last_mut() {
                            cur.push_str(&format!(" [image: {alt}] "));
                        }
                    } else if matches!(tag_name.as_str(), "td" | "th")
                        && let Some((_, cur)) = segments.last_mut()
                    {
                        // Dropped rather than skipped, so no later cell scans them again.
                        cur.truncate(cur.trim_end_matches([' ', '\t']).len());
                        if !cur.is_empty() && !cur.ends_with(['\n', '|']) {
                            cur.push_str(" | ");
                        }
                    }
                } else if tag_name == "pre" {
                    pre_depth = pre_depth.saturating_sub(1);
                    if let Some((_, cur)) = segments.last_mut() {
                        cur.push('\n');
                    }
                    push_seg(&mut segments, pre_depth > 0);
                } else if tag_name == "a"
                    && let Some(anchor) = open_anchor.take()
                {
                    close_anchor(&mut segments, anchor);
                }
                if matches!(
                    tag_name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "section"
                        | "article"
                        | "header"
                        | "footer"
                        | "blockquote"
                ) && let Some((_, cur)) = segments.last_mut()
                {
                    cur.push('\n');
                }
                i = end + 1;
                continue;
            }
        }

        // Advance by one UTF-8 char.
        let ch = html[i..].chars().next().unwrap();
        if let Some((_, cur)) = segments.last_mut() {
            cur.push(ch);
        }
        i += ch.len_utf8();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for (is_pre, raw_seg) in segments {
        let decoded = decode_basic_entities(&raw_seg);
        if is_pre {
            for line in decoded.lines() {
                let preserved = line.trim_end();
                if preserved.is_empty() {
                    if !prev_blank {
                        lines.push(String::new());
                        prev_blank = true;
                    }
                } else {
                    lines.push(preserved.to_owned());
                    prev_blank = false;
                }
            }
        } else {
            for line in decoded.lines() {
                let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
                if collapsed.is_empty() {
                    if !prev_blank {
                        lines.push(String::new());
                        prev_blank = true;
                    }
                } else {
                    lines.push(collapsed);
                    prev_blank = false;
                }
            }
        }
    }
    if truncated_unclosed {
        lines.push("[HTML truncated: unclosed tag or comment]".to_owned());
    }
    lines.join("\n").trim().to_owned()
}

fn decode_basic_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // Only look as far as an entity can reach: a page may be all ampersands.
        let Some(semi) = after
            .bytes()
            .take(13)
            .position(|b| b == b';')
            .filter(|&n| n > 0)
        else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        let decoded: Option<String> = if let Some(hex) = entity
            .strip_prefix("#x")
            .or_else(|| entity.strip_prefix("#X"))
        {
            u32::from_str_radix(hex, 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
        } else if let Some(dec) = entity.strip_prefix('#') {
            dec.parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
        } else {
            match entity {
                "nbsp" => Some(" ".to_owned()),
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" => Some("'".to_owned()),
                "mdash" => Some("—".to_owned()),
                "ndash" => Some("–".to_owned()),
                "hellip" => Some("…".to_owned()),
                "ldquo" => Some("“".to_owned()),
                "rdquo" => Some("”".to_owned()),
                "lsquo" => Some("‘".to_owned()),
                "rsquo" => Some("’".to_owned()),
                "copy" => Some("©".to_owned()),
                "reg" => Some("®".to_owned()),
                "trade" => Some("™".to_owned()),
                "middot" => Some("·".to_owned()),
                "bull" => Some("•".to_owned()),
                "times" => Some("×".to_owned()),
                "deg" => Some("°".to_owned()),
                "yen" => Some("¥".to_owned()),
                "euro" => Some("€".to_owned()),
                "pound" => Some("£".to_owned()),
                "laquo" => Some("«".to_owned()),
                "raquo" => Some("»".to_owned()),
                _ => None,
            }
        };
        if let Some(val) = decoded {
            out.push_str(&val);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_http_and_local_urls() {
        for url in [
            "http://localhost./",
            "http://[::ffff:127.0.0.1]/",
            "http://100.64.0.1",
            "http://[2002:7f00:1::]/",
            "http://169.254.169.254",
        ] {
            assert!(validate_public_http_url(url).is_err(), "{url}");
        }
        assert!(public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(validate_public_http_url("file:///etc/passwd").is_err());
        assert!(validate_public_http_url("http://localhost:8080/x").is_err());
        assert!(validate_public_http_url("http://127.0.0.1/x").is_err());
        assert!(validate_public_http_url("http://192.168.1.1/x").is_err());
        assert!(validate_public_http_url("https://example.com/docs").is_ok());
    }

    #[test]
    fn preserves_prose_and_self_closing_svg() {
        for mime in ["text/markdown", "text/html"] {
            let text = "Guide: charset=gbk 中文";
            assert_eq!(decode_web_bytes(text.as_bytes(), mime).0, text);
        }
        assert!(html_to_plain_text("<svg class='i'/><p>Main body</p>").contains("Main body"));
    }

    #[test]
    fn strips_scripts_styles_and_tags_cleanly() {
        let html = r#"<html><head><style>body{color:red}</style><script>alert(1)</script></head>
        <body><h1>Hello &amp; Welcome</h1><p>Line <b>one</b>.</p><p>Line two &lt;ok&gt;.</p></body></html>"#;
        let text = html_to_plain_text(html);
        assert!(text.contains("Hello & Welcome"));
        assert!(text.contains("Line one."));
        assert!(text.contains("Line two <ok>."));
        assert!(!text.contains("alert(1)"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn handles_utf8_multibyte_chars_after_lt_inside_skipped_blocks() {
        // `<span 广告>` places `i + "</script".len()` (8 bytes) inside the 3-byte UTF-8 '广' (bytes 6..9).
        let html = "<html><head><script>const s = \"<span 广告>广州新闻\"; if (a<广) {}</SCRIPT>\
            <style>/* <div 广告 */</style></head>\
            <body><h1>今日国际新闻</h1><p>广州与AI前沿动态。</p></body></html>";
        let text = html_to_plain_text(html);
        assert!(text.contains("今日国际新闻"));
        assert!(text.contains("广州与AI前沿动态。"));
        assert!(!text.contains("广告"));
        assert!(!text.contains("const s"));
    }

    #[test]
    fn decodes_gbk_charset_from_header_and_meta_tag() {
        let (encoded, _, _) = encoding_rs::GB18030.encode("<html><head><meta charset=\"gb18030\"></head><body><h1>中文新闻测试</h1></body></html>");
        let (decoded_meta, note_meta) = decode_web_bytes(&encoded, "text/html");
        assert!(decoded_meta.contains("中文新闻测试"), "{decoded_meta}");
        assert!(note_meta.as_deref().unwrap_or("").contains("gb18030"));

        let (encoded_gbk, _, _) = encoding_rs::GBK.encode("北京天气晴");
        let (decoded_hdr, note_hdr) = decode_web_bytes(&encoded_gbk, "text/plain; charset=gbk");
        assert_eq!(decoded_hdr, "北京天气晴");
        assert!(note_hdr.is_some());
    }

    #[test]
    fn preserves_links_quoted_gt_entities_and_marks_truncated_snippets() {
        let html = r#"<div title="a > b"><p>Read <a href="https://example.com/news">Breaking &ldquo;AI&rdquo; &#8217;26 &mdash; News</a></p></div>"#;
        let text = html_to_plain_text(html);
        assert!(!text.contains("b\">"), "{text}");
        assert!(
            text.contains("Breaking “AI” ’26 — News (https://example.com/news)"),
            "{text}"
        );

        let long_snippet = "a".repeat(600);
        let formatted = format_search_snippet(&long_snippet, 500);
        assert!(formatted.ends_with("... [truncated]"), "{formatted}");
        assert_eq!(format_search_snippet("short text", 500), "short text");
    }

    #[test]
    fn html_to_plain_text_preserves_pre_indent_table_cells_img_alt_and_marks_unclosed() {
        let html = r#"<html><body>
            <table><tr><th>Key</th><th>Val</th></tr><tr><td>foo</td><td>bar</td></tr></table>
            <pre><code>def f():
    if True:
        return 42</code></pre>
            <img src="x.png" alt="Architecture diagram">
            <!-- unclosed comment
            <p>lost tail</p>
        </body></html>"#;
        let text = html_to_plain_text(html);
        assert!(text.contains("Key | Val"), "{text}");
        assert!(text.contains("foo | bar"), "{text}");
        assert!(text.contains("    if True:"), "{text}");
        assert!(text.contains("        return 42"), "{text}");
        assert!(text.contains("[image: Architecture diagram]"), "{text}");
        assert!(
            text.contains("[HTML truncated: unclosed tag or comment]"),
            "{text}"
        );
    }

    #[test]
    fn bare_angle_brackets_and_apostrophes_do_not_swallow_text() {
        let text = html_to_plain_text(
            "<p>if a < b and c > d then stop</p><p title=x don't>it's <b>here</b></p><p>end</p>",
        );
        assert_eq!(text, "if a < b and c > d then stop\n\nit's here\n\nend");
        // Quoted values still hide their brackets.
        assert_eq!(
            html_to_plain_text("<a title = 'a > b' href=\"/x\">go</a>"),
            "go (/x)"
        );
    }

    #[test]
    fn an_unclosed_link_does_not_take_over_the_next_one() {
        let text = html_to_plain_text("<a href='/1'>one <a href='/2'>two</a> <a name=t>top</a>");
        assert_eq!(text, "one (/1)two (/2) top");
    }

    /// Hostile pages must not occupy the thread that also handles Esc.
    #[test]
    fn hostile_pages_are_converted_in_linear_time() {
        let shapes = [
            "<a",
            "<<",
            "</",
            "<a '",
            "<a =\"",
            "<a =\">\"",
            "<a ='\"<b =\"'",
            "&",
            "&amp",
            " <td>",
            "<script",
            "<a href=x>y",
        ];
        for shape in shapes {
            let page = shape.repeat(MAX_RAW_FETCH_BYTES / shape.len());
            let started = std::time::Instant::now();
            html_to_plain_text(&page);
            // Well under a second when linear, minutes when quadratic (unoptimized).
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{shape:?} took {:?}",
                started.elapsed()
            );
        }
        let cells = format!("{}{}", " ".repeat(200_000), "<td>".repeat(60_000));
        let closes = format!("{}{}", "<a href=x>y".repeat(20_000), "</a>".repeat(60_000));
        for page in [cells, closes] {
            let started = std::time::Instant::now();
            html_to_plain_text(&page);
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}
