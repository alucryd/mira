//! The dashboard's pages and its accounts, on the same rows as Python.
use crate::{
    Result, Shared, admin, indexing, insights, installs, links, notices, pages, rules,
    store::{Store, User},
    vulnerabilities,
};
use axum::{
    Extension, Json, Router,
    extract::{FromRequest, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tower_http::services::{ServeDir, ServeFile};

pub(crate) const COOKIE: &str = "mira_session";
const WEEK: u32 = 7 * 86400;
const ROUNDS: u32 = 600_000;
/// Checked when the user does not exist, so that this takes as long.
const NOBODY: &str = "pbkdf2$600000$00$00";

/// Each password takes a CPU core for a moment, and anyone can try to sign in.
static HASHING: Semaphore = Semaphore::const_new(2);

pub(crate) type App = Arc<Shared>;
pub(crate) type Reply = std::result::Result<Response, Failure>;

/// Python uses `error` for accounts and `detail` elsewhere. The pages read both.
pub(crate) struct Failure(pub StatusCode, pub &'static str, pub String);

fn refuse<T>(status: StatusCode, message: &str) -> std::result::Result<T, Failure> {
    Err(Failure(status, "error", message.into()))
}

fn invalid<T>(message: &str) -> std::result::Result<T, Failure> {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    Err(Failure(status, "detail", message.into()))
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({(self.1):self.2}))).into_response()
    }
}

impl From<&'static str> for Failure {
    fn from(reason: &'static str) -> Self {
        eprintln!("Mira dashboard request failed: {reason}");
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        Self(status, "detail", "Internal server error".into())
    }
}

/// A JSON body. It needs the JSON content type, which a form on another site
/// cannot send.
pub(crate) struct Body<T>(pub T);

impl<S: Send + Sync, T> FromRequest<S> for Body<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = Failure;
    async fn from_request(request: Request, state: &S) -> std::result::Result<Self, Failure> {
        match Json::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            // The reason can quote the body, which may hold a password.
            Err(_) => invalid("Invalid request body"),
        }
    }
}

pub(crate) fn store(app: &App) -> Result<&Store> {
    app.store.as_ref().ok_or("missing database")
}

pub(crate) fn random<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|_| "no random numbers")?;
    Ok(hex::encode(bytes))
}

fn derive(password: &str, salt: &[u8], rounds: u32) -> String {
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut key);
    hex::encode(key)
}

fn matches(password: &str, stored: &str) -> bool {
    let parts: Vec<_> = stored.split('$').collect();
    let (found, expected) = match parts[..] {
        ["pbkdf2", rounds, salt, expected] => {
            let (Ok(rounds), Ok(salt)) = (rounds.parse(), hex::decode(salt)) else {
                return false;
            };
            (derive(password, &salt, rounds), expected)
        }
        // Python replaces these at the next sign-in, and so do we.
        _ => (
            hex::encode(Sha256::digest(format!("mira_salt_v1:{password}"))),
            stored,
        ),
    };
    found.as_bytes().ct_eq(expected.as_bytes()).into()
}

async fn compute<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let _permit = HASHING.acquire().await.map_err(|_| "server is stopping")?;
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "password check failed")
}

async fn set_password(store: &Store, user: i32, password: String) -> Result<()> {
    store.set_password(user, &hash(password).await?).await
}

async fn hash(password: String) -> Result<String> {
    let salt = random::<16>()?;
    compute(move || {
        let bytes = hex::decode(&salt).unwrap_or_default();
        format!(
            "pbkdf2${ROUNDS}${salt}${}",
            derive(&password, &bytes, ROUNDS)
        )
    })
    .await
}

async fn authenticate(store: &Store, name: &str, password: String) -> Result<Option<User>> {
    let (user, stored) = match store.credentials(name).await? {
        Some((user, stored)) => (Some(user), stored),
        None => (None, NOBODY.into()),
    };
    let legacy = !stored.starts_with("pbkdf2$");
    let given = password.clone();
    let right = compute(move || matches(&given, &stored)).await?;
    let user = user.filter(|_| right);
    if legacy && let Some(user) = &user {
        set_password(store, user.id, password).await?;
    }
    Ok(user)
}

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// Everything in the API but signing in needs a session.
async fn signed_in(State(app): State<App>, mut request: Request, next: Next) -> Reply {
    // Only `/mcp` sets this, after checking the key. HTTP cannot carry it.
    if request.extensions().get::<User>().is_some() {
        return Ok(next.run(request).await);
    }
    let Some(token) = token(request.headers()) else {
        return refuse(StatusCode::UNAUTHORIZED, "Not authenticated");
    };
    let Some(user) = store(&app)?.session(token).await? else {
        return refuse(StatusCode::UNAUTHORIZED, "Session expired");
    };
    request.extensions_mut().insert(user);
    Ok(next.run(request).await)
}

async fn admins(request: Request, next: Next) -> Reply {
    if request.extensions().get::<User>().is_some_and(|u| u.admin) {
        Ok(next.run(request).await)
    } else {
        refuse(StatusCode::FORBIDDEN, "Admin access required")
    }
}

pub(crate) fn done() -> Reply {
    Ok(Json(json!({"ok":true})).into_response())
}

#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}

async fn login(State(app): State<App>, headers: HeaderMap, Body(body): Body<Login>) -> Reply {
    let store = store(&app)?;
    let Some(user) = authenticate(store, &body.username, body.password).await? else {
        return refuse(StatusCode::UNAUTHORIZED, "Invalid credentials");
    };
    let token = random::<32>()?;
    store.sign_in(user.id, &token, WEEK).await?;
    // A proxy that ends HTTPS says so here. A client that lies about it only
    // affects its own cookie.
    let https = headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v == "https");
    let secure = if https { "; Secure" } else { "" };
    let cookie =
        format!("{COOKIE}={token}; HttpOnly; Max-Age={WEEK}; Path=/; SameSite=lax{secure}");
    let user = json!({"id":user.id,"username":user.name,"is_admin":user.admin,"theme":user.theme});
    let body = Json(json!({"ok":true,"user":user}));
    Ok(([(header::SET_COOKIE, cookie)], body).into_response())
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Reply {
    if let Some(token) = token(&headers) {
        store(&app)?.sign_out(token).await?;
    }
    let cookie = format!("{COOKIE}=; Max-Age=0; Path=/; SameSite=lax");
    let body = Json(json!({"ok":true}));
    Ok(([(header::SET_COOKIE, cookie)], body).into_response())
}

fn profile(user: &User) -> Value {
    json!({"id":user.id,"username":user.name,"is_admin":user.admin,"theme":user.theme,
        "last_login_at":user.seen})
}

async fn me(Extension(user): Extension<User>) -> Json<Value> {
    Json(profile(&user))
}

#[derive(Deserialize)]
struct Theme {
    theme: String,
}

async fn theme(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(body): Body<Theme>,
) -> Reply {
    if !matches!(&*body.theme, "dark" | "light") {
        return refuse(StatusCode::BAD_REQUEST, "Theme must be 'dark' or 'light'");
    }
    store(&app)?.set_theme(user.id, &body.theme).await?;
    Ok(Json(json!({"ok":true,"theme":body.theme})).into_response())
}

#[derive(Deserialize)]
struct Change {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(app): State<App>,
    Extension(user): Extension<User>,
    headers: HeaderMap,
    Body(body): Body<Change>,
) -> Reply {
    if body.new_password.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "New password cannot be empty");
    }
    let store = store(&app)?;
    if authenticate(store, &user.name, body.current_password)
        .await?
        .is_none()
    {
        return refuse(StatusCode::BAD_REQUEST, "Current password is incorrect");
    }
    set_password(store, user.id, body.new_password).await?;
    // Sessions opened with the old password end, except the one in use.
    store.end_sessions(user.id, token(&headers)).await?;
    done()
}

async fn users(State(app): State<App>) -> Reply {
    let users = store(&app)?.users().await?;
    Ok(Json(users.iter().map(profile).collect::<Vec<_>>()).into_response())
}

#[derive(Deserialize)]
struct NewUser {
    username: String,
    password: String,
    #[serde(default)]
    is_admin: bool,
}

async fn create_user(State(app): State<App>, Body(body): Body<NewUser>) -> Reply {
    if body.username.is_empty() || body.password.is_empty() {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Username and password are required",
        );
    }
    let hash = hash(body.password).await?;
    let created = store(&app)?
        .create_user(&body.username, &hash, body.is_admin)
        .await?;
    match created {
        Some(user) => Ok(Json(profile(&user)).into_response()),
        None => refuse(StatusCode::BAD_REQUEST, "Username already exists"),
    }
}

async fn delete_user(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
) -> Reply {
    if id == user.id {
        return refuse(StatusCode::BAD_REQUEST, "Cannot delete yourself");
    }
    store(&app)?.delete_user(id).await?;
    done()
}

#[derive(Deserialize)]
struct Reset {
    new_password: String,
}

async fn reset_password(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
    headers: HeaderMap,
    Body(body): Body<Reset>,
) -> Reply {
    if body.new_password.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "New password cannot be empty");
    }
    let store = store(&app)?;
    set_password(store, id, body.new_password).await?;
    // This is how an admin locks out whoever knows the old password.
    let keep = token(&headers).filter(|_| id == user.id);
    store.end_sessions(id, keep).await?;
    done()
}

async fn keys(State(app): State<App>, Extension(user): Extension<User>) -> Reply {
    let keys: Vec<_> = store(&app)?
        .keys(user.id)
        .await?
        .into_iter()
        .map(|(id, name, access, created, expires)| {
            json!({"id":id,"name":name,"access":access,"created_at":created,"expires_at":expires})
        })
        .collect();
    Ok(Json(keys).into_response())
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    #[serde(default)]
    access: Access,
    expires_in_days: Option<u32>,
    current_password: String,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Access {
    #[default]
    ReadOnly,
    ReadWrite,
}

async fn create_key(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(body): Body<NewKey>,
) -> Reply {
    if !(1..=80).contains(&body.name.chars().count())
        || body
            .expires_in_days
            .is_some_and(|d| !(1..=3650).contains(&d))
    {
        return invalid("Invalid name or expiry");
    }
    let fail = |status, reason: &str| Err(Failure(status, "detail", reason.into()));
    let name = body.name.trim();
    if name.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "A key name is required");
    }
    if body.access == Access::ReadWrite && !user.admin {
        return fail(StatusCode::FORBIDDEN, "Admin access required");
    }
    let store = store(&app)?;
    if authenticate(store, &user.name, body.current_password)
        .await?
        .is_none()
    {
        return fail(StatusCode::FORBIDDEN, "Current password is incorrect");
    }
    let key = format!("mira_mcp_{}", random::<32>()?);
    let hash = hex::encode(Sha256::digest(&key));
    let access = match body.access {
        Access::ReadOnly => "read-only",
        Access::ReadWrite => "read-write",
    };
    store
        .create_key(
            user.id,
            &random::<12>()?,
            &hash,
            name,
            access,
            body.expires_in_days,
        )
        .await?;
    // This is the only time the key is shown.
    let headers = [(header::CACHE_CONTROL, "no-store")];
    Ok((StatusCode::CREATED, headers, Json(json!({"key":key}))).into_response())
}

async fn revoke_key(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Reply {
    if store(&app)?.revoke_key(user.id, &id).await? {
        done()
    } else {
        Err(Failure(
            StatusCode::NOT_FOUND,
            "detail",
            "Key not found".into(),
        ))
    }
}

async fn version(State(app): State<App>) -> Reply {
    let name = store(&app)?.setting("bot_name").await?;
    let name = name.filter(|s| !s.is_empty());
    let version = concat!(env!("CARGO_PKG_VERSION"), " (Rust)");
    let bot = name.as_ref().unwrap_or(&app.bot);
    Ok(Json(json!({"version":version,"bot_name":bot})).into_response())
}

async fn setup(State(app): State<App>) -> Reply {
    let store = store(&app)?;
    let complete = store.setting("setup_complete").await?.as_deref() == Some("true");
    let repos = store.repo_count().await?;
    Ok(Json(json!({"setup_complete":complete,"repo_count":repos})).into_response())
}

pub(crate) async fn missing() -> Failure {
    Failure(
        StatusCode::NOT_IMPLEMENTED,
        "detail",
        "Not available in the Rust server yet".into(),
    )
}

pub(crate) fn api(app: App) -> Router {
    let admins_only = Router::new()
        .route("/api/auth/users", get(users).post(create_user))
        .route("/api/auth/users/{id}", delete(delete_user))
        .route("/api/auth/users/{id}/password", post(reset_password))
        .merge(insights::routes())
        .merge(admin::routes())
        .merge(indexing::admin_routes())
        .merge(installs::admin_routes())
        .merge(notices::admin_routes())
        .route_layer(axum::middleware::from_fn(admins));
    Router::new()
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/me", get(me))
        .route("/api/auth/theme", put(theme))
        .route("/api/auth/change-password", post(change_password))
        .route("/api/auth/mcp-keys", get(keys).post(create_key))
        .route("/api/auth/mcp-keys/{id}", delete(revoke_key))
        .route("/api/version", get(version))
        .route("/api/setup/status", get(setup))
        .route("/api/{*rest}", any(missing))
        .merge(admins_only)
        .merge(admin::model_routes())
        .merge(rules::routes())
        .merge(pages::routes())
        .merge(indexing::routes())
        .merge(installs::routes())
        .merge(links::routes())
        .merge(vulnerabilities::routes())
        .route_layer(from_fn_with_state(app.clone(), signed_in))
        .route("/api/auth/login", post(login))
        .with_state(app)
}

/// The API and the built pages in this directory.
pub(crate) fn with_pages(mut api: Router, dist: PathBuf, without_mcp: bool) -> Router {
    if without_mcp {
        // The pages must not answer in its place.
        api = api.route("/mcp", any(|| async { StatusCode::NOT_FOUND }));
    }
    // Other paths are pages that the browser draws itself.
    let index = ServeFile::new(dist.join("index.html"));
    api.fallback_service(ServeDir::new(dist).fallback(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_session_among_other_cookies() {
        let mut headers = HeaderMap::new();
        assert_eq!(token(&headers), None);
        headers.insert(header::COOKIE, "mira_session2=b; a=1".parse().unwrap());
        assert_eq!(token(&headers), None);
        headers.append(header::COOKIE, "x=y; mira_session=t=1".parse().unwrap());
        assert_eq!(token(&headers), Some("t=1"));
    }

    #[test]
    fn damaged_hashes_never_match() {
        for stored in [
            "",
            "pbkdf2$1$00",
            "pbkdf2$x$00$",
            "pbkdf2$1$zz$",
            "pbkdf2$1$00$",
        ] {
            assert!(!matches("", stored), "{stored}");
        }
    }
}
