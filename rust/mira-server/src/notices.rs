//! Tells other services about finished reviews and indexes, at the addresses
//! admins configured. A failure is logged and never holds up a review.
use crate::{
    Result, Shared,
    dashboard::{App, Body, Failure, Reply, done, random, store},
    pages::{not_found, read},
    store::{Record, Store, now},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use mira_core::{confidence::Severity, scheduler::PullRequest};
use reqwest::{Client, Url, redirect};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

const COMPLETED: &str = "review.completed";
const SEVERE: &str = "review.high_severity";
const FAILED: &str = "review.failed";
const INDEXED: &str = "indexing.completed";

/// For the page: the name, label and description of each event.
const EVENTS: [[&str; 3]; 4] = [
    [
        COMPLETED,
        "Review completed",
        "After Mira finishes reviewing a pull request.",
    ],
    [
        SEVERE,
        "High-severity findings",
        "When a review surfaces a blocker or warning.",
    ],
    [
        FAILED,
        "Review failed",
        "When a review errors out instead of completing.",
    ],
    [
        INDEXED,
        "Indexing completed",
        "When a repository finishes indexing.",
    ],
];

const SEVERITIES: [(Severity, &str); 4] = [
    (Severity::Blocker, "blocker"),
    (Severity::Warning, "warning"),
    (Severity::Suggestion, "suggestion"),
    (Severity::Nitpick, "nitpick"),
];

fn parse(url: &str) -> Option<Url> {
    // The parser would drop some of these silently.
    if url.chars().any(char::is_control) {
        return None;
    }
    let url = Url::parse(url).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then_some(url)
}

/// What the receiver understands.
fn format(url: &str) -> &'static str {
    let Some(url) = parse(url) else {
        return "generic";
    };
    let host = url.host_str().unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    if host == "hooks.slack.com"
        // Discord's own format is not supported, only this variant.
        || matches!(host, "discord.com" | "discordapp.com") && path.ends_with("/slack")
    {
        "slack"
    } else if host == "webhook.office.com"
        || host.ends_with(".webhook.office.com")
        || host.ends_with(".logic.azure.com")
    {
        "teams"
    } else {
        "generic"
    }
}

/// Enough to recognize an address without giving away its key.
fn masked(url: &str) -> String {
    let Some(parsed) = parse(url) else {
        return "(invalid URL)".into();
    };
    let start = url.chars().count().saturating_sub(4);
    let end: String = url.chars().skip(start).collect();
    let host = parsed.host_str().unwrap_or_default();
    format!("{}://{host}/…{end}", parsed.scheme())
}

/// Title, text and color.
fn message(event: &str, data: &Value) -> (String, String, &'static str) {
    let text = |key: &str| data[key].as_str().unwrap_or_default();
    let count = |value: &Value| value.as_u64().unwrap_or_default();
    let repo = text("repo");
    let pr = format!("{repo} #{}", data["number"]);
    let link = format!("*<{}|{pr}>* — ", text("pr_url"));
    match event {
        COMPLETED => {
            let outcome = &data["outcome"];
            if outcome.is_null() {
                let (comments, issues) = (count(&data["comments"]), count(&data["key_issues"]));
                let text = format!("{link}{comments} comment(s), {issues} key issue(s)");
                return (format!("✅ Mira reviewed {pr}"), text, "2EB67D");
            }
            let word = |key: &str| outcome[key].as_str().unwrap_or("unknown");
            let (status, coverage) = (word("status"), word("coverage"));
            let (sign, color) = if status == "complete" && coverage == "complete" {
                ("✅", "2EB67D")
            } else {
                ("⚠️", "ECB22E")
            };
            let [retained, delivered, failed, unknown] =
                ["retained", "delivered", "failed", "unknown"].map(|key| count(&outcome[key]));
            let text = format!(
                "{link}{retained} retained, {delivered} confirmed delivered, \
                 {failed} not delivered, {unknown} unconfirmed. \
                 Review {coverage}; finding delivery {status}."
            );
            (format!("{sign} Mira reviewed {pr}"), text, color)
        }
        SEVERE => {
            let found = SEVERITIES.iter().filter_map(|(_, name)| {
                let count = data["severities"][name].as_u64()?;
                Some(format!("{count} {name}"))
            });
            let found = found.collect::<Vec<_>>().join(", ");
            let title = format!("🛑 Mira found high-severity issues in {pr}");
            (title, format!("{link}{found}"), "E01E5A")
        }
        FAILED => {
            let text = format!("{link}review failed: {}", text("error"));
            (format!("❌ Mira review failed for {pr}"), text, "E01E5A")
        }
        _ => {
            let files = count(&data["files_indexed"]);
            let text =
                format!("*{repo}* is indexed — {files} file(s) ready for cross-repo context.");
            let title = format!("📚 Mira finished indexing {repo}");
            (title, text, "2EB67D")
        }
    }
}

fn render(event: &str, data: &Value, format: &str, now: f64) -> Value {
    let (title, text, color) = message(event, data);
    match format {
        "slack" => json!({"text":title,"blocks":[
            {"type":"section","text":{"type":"mrkdwn","text":format!("*{title}*\n{text}")}}]}),
        "teams" => json!({"@type":"MessageCard","@context":"http://schema.org/extensions",
            "summary":title,"themeColor":color,"title":title,"text":text}),
        _ => json!({"event":event,"timestamp":now,"data":data}),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(matches!(a, 0 | 10 | 127 | 224..)
        || (a == 100 && b & 0xc0 == 64) // Shared, as used by some VPNs and clouds.
        || (a == 169 && b == 254)
        || (a == 172 && b & 0xf0 == 16)
        || (a == 192 && b == 168)
        || (a == 198 && b & 0xfe == 18)
        || matches!((a, b, c), (192, 0, 0 | 2) | (198, 51, 100) | (203, 0, 113)))
}

/// Only what is in use on the Internet. That leaves out addresses with an IPv4
/// address inside, which could be a private one.
fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000
        && !(a == 0x2001 && b < 0x200)
        && !(a == 0x2001 && b == 0xdb8)
        && a != 0x2002
        && !(a == 0x3fff && b < 0x1000)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

const PRIVATE: &str = "URL points to a private or internal address";

/// A client that only connects to addresses checked here. Looking the name up
/// again could give another answer.
async fn client(url: &Url, allowed: &[String]) -> std::result::Result<Client, &'static str> {
    let builder = Client::builder()
        .user_agent("mira")
        .redirect(redirect::Policy::none())
        // A proxy would look the name up itself.
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));
    let name = url.host_str().ok_or("invalid URL")?;
    let literal = name.trim_matches(['[', ']']).parse::<IpAddr>();
    let builder = match literal {
        Ok(ip) if is_public(ip) => builder,
        Ok(_) => return Err(PRIVATE),
        Err(_) if name == "localhost" => return Err(PRIVATE),
        Err(_) if allowed.iter().any(|host| host == name) => builder,
        Err(_) => {
            let port = url.port_or_known_default().unwrap_or_default();
            let found = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((name, port)),
            );
            let found: Vec<SocketAddr> = match found.await {
                Ok(Ok(found)) => found.collect(),
                _ => return Err("host not found"),
            };
            if found.is_empty() {
                return Err("host not found");
            }
            if !found.iter().all(|address| is_public(address.ip())) {
                return Err(PRIVATE);
            }
            builder.resolve_to_addrs(name, &found)
        }
    };
    builder.build().map_err(|_| "could not create HTTP client")
}

/// Whether it arrived, and a reason to show. Never contains the URL.
async fn deliver(allowed: &[String], url: &str, event: &str, data: &Value) -> (bool, String) {
    let Some(address) = parse(url) else {
        return (false, "invalid URL".into());
    };
    let client = match client(&address, allowed).await {
        Ok(client) => client,
        Err(reason) => return (false, reason.into()),
    };
    let body = render(event, data, format(url), now().unwrap_or_default());
    let mut detail = String::new();
    for _ in 0..2 {
        detail = match client.post(address.clone()).json(&body).send().await {
            Ok(reply) => {
                let detail = format!("HTTP {}", reply.status().as_u16());
                if !reply.status().is_server_error() {
                    return (reply.status().is_success(), detail);
                }
                detail
            }
            Err(error) if error.is_connect() => "connection failed".into(),
            // It may have arrived, so a second one could be a duplicate.
            Err(_) => return (false, "no reply".into()),
        };
    }
    (false, detail)
}

/// Send events in the background, to everyone who wants them.
// shortcut: a restart loses what is under way. Store them when someone needs
// every event.
fn send(shared: &Arc<Shared>, events: Vec<&'static str>, data: Value) {
    // A read-only trial leaves this to Python.
    if !shared.publish || shared.store.is_none() {
        return;
    }
    let shared = shared.clone();
    tokio::spawn(async move {
        let Some(store) = &shared.store else {
            return;
        };
        let hooks = match list(store).await {
            Ok(hooks) => hooks,
            Err(reason) => return eprintln!("Mira webhooks not sent: {reason}"),
        };
        for event in events {
            for hook in &hooks {
                let wanted = hook["events"].as_array().into_iter().flatten();
                if hook["enabled"] == false || !wanted.into_iter().any(|e| e == event) {
                    continue;
                }
                let url = hook["url"].as_str().unwrap_or_default();
                let (sent, detail) = deliver(&shared.webhook_hosts, url, event, &data).await;
                if !sent {
                    eprintln!(
                        "Mira webhook {} did not get {event}: {detail}",
                        hook["name"]
                    );
                }
            }
        }
    });
}

pub(crate) fn reviewed(shared: &Arc<Shared>, pr: &PullRequest, review: &Record) {
    let mut severities = serde_json::Map::new();
    for (severity, name) in SEVERITIES {
        let of = review.comments.iter().filter(|c| c.severity == severity);
        let count = of.count();
        if count > 0 {
            severities.insert(name.into(), count.into());
        }
    }
    let mut events = vec![COMPLETED];
    if severities.contains_key("blocker") || severities.contains_key("warning") {
        events.push(SEVERE);
    }
    let mut outcome = review.outcome.clone();
    // Paths, models and errors are not for others.
    if let Some(outcome) = outcome.as_object_mut() {
        outcome.remove("diagnostics");
    }
    let data = json!({"repo":pr.repo,"pr_url":review.url,"number":pr.number,
        "comments":review.comments.len(),"key_issues":review.key_issues,
        "severities":severities,"outcome":outcome});
    send(shared, events, data);
}

pub(crate) fn failed(shared: &Arc<Shared>, pr: &PullRequest, reason: &str) {
    let url = format!("https://github.com/{}/pull/{}", pr.repo, pr.number);
    let data = json!({"repo":pr.repo,"pr_url":url,"number":pr.number,"error":reason});
    send(shared, vec![FAILED], data);
}

pub(crate) fn indexed(shared: &Arc<Shared>, repo: &str, files: usize) {
    let data = json!({"repo":repo,"files_indexed":files});
    send(shared, vec![INDEXED], data);
}

const KEY: &str = "webhooks";

fn entries(stored: &str) -> Vec<Value> {
    serde_json::from_str(stored).unwrap_or_default()
}

async fn list(store: &Store) -> Result<Vec<Value>> {
    let stored = store.setting(KEY).await?;
    Ok(stored.map(|s| entries(&s)).unwrap_or_default())
}

/// Change the list, one admin at a time.
async fn edit<T>(
    store: &Store,
    change: impl FnOnce(&mut Vec<Value>) -> std::result::Result<T, Failure>,
) -> std::result::Result<T, Failure> {
    let mut tx = read(store.pool.begin()).await?;
    let query = sqlx::query(
        "INSERT INTO settings (key, value) VALUES ($1, '[]') ON CONFLICT (key) DO NOTHING",
    );
    read(query.bind(KEY).execute(&mut *tx)).await?;
    let query = sqlx::query_scalar("SELECT value FROM settings WHERE key=$1 FOR UPDATE");
    let stored: String = read(query.bind(KEY).fetch_one(&mut *tx)).await?;
    let mut hooks = entries(&stored);
    let result = change(&mut hooks)?;
    let query = sqlx::query("UPDATE settings SET value=$2 WHERE key=$1");
    let query = query.bind(KEY).bind(json!(hooks).to_string());
    read(query.execute(&mut *tx)).await?;
    read(tx.commit()).await?;
    Ok(result)
}

/// An entry as Python stores it, with defaults for what is missing.
fn entry(hook: &Value) -> Value {
    json!({"id":hook["id"].as_str().unwrap_or_default(),
        "name":hook["name"].as_str().unwrap_or_default(),
        "url":hook["url"].as_str().unwrap_or_default(),
        "events":hook["events"].as_array().cloned().unwrap_or_default(),
        "enabled":hook["enabled"] != false})
}

/// An entry for the list, without its secret.
fn shown(hook: &Value) -> Value {
    let mut shown = entry(hook);
    let url = shown["url"].take();
    let url = url.as_str().unwrap_or_default();
    shown["url_masked"] = masked(url).into();
    shown["format"] = format(url).into();
    if let Some(shown) = shown.as_object_mut() {
        shown.remove("url");
    }
    shown
}

/// The body of both requests. Creating needs a URL, and changing keeps what is
/// absent.
#[derive(Deserialize)]
struct Fields {
    name: Option<String>,
    url: Option<String>,
    events: Option<Vec<String>>,
    enabled: Option<bool>,
}

impl Fields {
    fn apply(self, hook: &mut Value) -> std::result::Result<(), Failure> {
        let refuse = |reason: String| Err(Failure(StatusCode::BAD_REQUEST, "detail", reason));
        *hook = entry(hook);
        if let Some(name) = self.name {
            hook["name"] = name.into();
        }
        // The page sends an empty one to keep the secret.
        if let Some(url) = self.url.filter(|url| !url.is_empty()) {
            hook["url"] = url.trim().into();
        }
        if let Some(events) = self.events {
            let known = |event: &&String| !EVENTS.iter().any(|[name, ..]| name == event);
            if let Some(event) = events.iter().find(known) {
                return refuse(format!("Unknown event: {event:?}"));
            }
            hook["events"] = events.into();
        }
        if let Some(enabled) = self.enabled {
            hook["enabled"] = enabled.into();
        }
        if parse(hook["url"].as_str().unwrap_or_default()).is_none() {
            return refuse("URL must be a valid http(s) URL with a hostname".into());
        }
        Ok(())
    }
}

fn find<'a>(hooks: &'a mut [Value], id: &str) -> std::result::Result<&'a mut Value, Failure> {
    match hooks.iter_mut().find(|hook| hook["id"] == id) {
        Some(hook) => Ok(hook),
        None => not_found("Webhook not found".into()),
    }
}

async fn all(State(app): State<App>) -> Reply {
    let hooks: Vec<_> = list(store(&app)?).await?.iter().map(shown).collect();
    let events = EVENTS.map(
        |[value, label, description]| json!({"value":value,"label":label,"description":description}),
    );
    Ok(Json(json!({"webhooks":hooks,"available_events":events})).into_response())
}

/// With the full URL, for the form.
async fn one(State(app): State<App>, Path(id): Path<String>) -> Reply {
    let mut hooks = list(store(&app)?).await?;
    let mut hook = entry(find(&mut hooks, &id)?);
    hook["format"] = format(hook["url"].as_str().unwrap_or_default()).into();
    Ok(Json(hook).into_response())
}

async fn create(State(app): State<App>, Body(body): Body<Fields>) -> Reply {
    let mut hook = json!({"id":random::<16>()?});
    body.apply(&mut hook)?;
    let answer = shown(&hook);
    let add = |hooks: &mut Vec<Value>| {
        hooks.push(hook);
        Ok(())
    };
    edit(store(&app)?, add).await?;
    Ok(Json(answer).into_response())
}

async fn change(State(app): State<App>, Path(id): Path<String>, Body(body): Body<Fields>) -> Reply {
    let change = |hooks: &mut Vec<Value>| {
        let hook = find(hooks, &id)?;
        body.apply(hook)?;
        Ok(shown(hook))
    };
    Ok(Json(edit(store(&app)?, change).await?).into_response())
}

async fn remove(State(app): State<App>, Path(id): Path<String>) -> Reply {
    let remove = |hooks: &mut Vec<Value>| {
        find(hooks, &id)?;
        hooks.retain(|hook| hook["id"] != id.as_str());
        Ok(())
    };
    edit(store(&app)?, remove).await?;
    done()
}

/// Send an example, so it also works in a read-only trial.
async fn test(State(app): State<App>, Path(id): Path<String>) -> Reply {
    let mut hooks = list(store(&app)?).await?;
    let hook = find(&mut hooks, &id)?;
    let data = json!({"repo":"octocat/hello-world","number":42,"title":"Add widget",
        "pr_url":"https://github.com/octocat/hello-world/pull/42","comments":3,"key_issues":1,
        "severities":{"blocker":1,"warning":2}});
    let url = hook["url"].as_str().unwrap_or_default();
    let (ok, detail) = deliver(&app.webhook_hosts, url, COMPLETED, &data).await;
    Ok(Json(json!({"ok":ok,"detail":detail})).into_response())
}

pub(crate) fn admin_routes() -> Router<App> {
    Router::new()
        .route("/api/admin/webhooks", get(all).post(create))
        .route(
            "/api/admin/webhooks/{id}",
            get(one).put(change).delete(remove),
        )
        .route("/api/admin/webhooks/{id}/test", post(test))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `compat/test_notices.py` checks that Python agrees with this file.
    #[test]
    fn messages_and_addresses_match_python() {
        let cases: Value = serde_json::from_str(include_str!("../../compat/notices.json")).unwrap();
        for case in cases["messages"].as_array().unwrap() {
            let event = case["event"].as_str().unwrap();
            for name in ["slack", "teams"] {
                let body = render(event, &case["data"], name, 0.0);
                assert_eq!(body, case[name], "{event}");
            }
        }
        for case in cases["urls"].as_array().unwrap() {
            let url = case["url"].as_str().unwrap();
            assert_eq!(format(url), case["format"], "{url}");
            assert_eq!(masked(url), case["masked"], "{url}");
        }
        for (key, public) in [("public", true), ("private", false)] {
            for ip in cases[key].as_array().unwrap() {
                let ip = ip.as_str().unwrap();
                assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
            }
        }
    }

    #[tokio::test]
    async fn internal_addresses_are_refused() {
        let allowed = [
            "localhost".into(),
            "127.0.0.1".into(),
            "chat.internal".into(),
        ];
        for (url, refused) in [
            ("http://localhost/", true),
            ("http://127.1/", true),
            ("http://2130706433/", true),
            ("http://[::1]/", true),
            ("http://[::ffff:169.254.169.254]/", true),
            ("http://169.254.169.254/latest", true),
            ("http://chat.internal/", false),
            ("https://8.8.8.8/", false),
        ] {
            let client = client(&parse(url).unwrap(), &allowed).await;
            assert_eq!(client.is_err(), refused, "{url}");
        }
    }
}
