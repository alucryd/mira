//! The dashboard's pages, inside the binary.
use axum::{
    Router,
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rust_embed::Embed;

#[derive(Embed)]
#[folder = "../../ui/mira/dist"]
struct Pages;

async fn page(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    // Other paths are pages that the browser draws itself.
    let (path, file) = match Pages::get(path) {
        Some(file) => (path, Some(file)),
        None => ("index.html", Pages::get("index.html")),
    };
    let Some(file) = file else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The names in this folder change with their content.
    let cache = match path.starts_with("assets/") {
        true => "public, max-age=31536000, immutable",
        false => "no-cache",
    };
    let kind = HeaderValue::from_str(file.metadata.mimetype());
    let kind = kind.unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
    ];
    (headers, file.data).into_response()
}

pub(crate) fn serve(api: Router) -> Router {
    api.fallback(get(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn serves_files_and_draws_other_paths_as_pages() {
        let app = serve(Router::new().route("/api/x", get(|| async { "api" })));
        let ask = async |method: &str, path: &str| {
            let request = Request::builder().method(method).uri(path);
            let request = request.body(Body::empty()).unwrap();
            let Ok(response) = app.clone().oneshot(request).await;
            let header = |name| {
                response
                    .headers()
                    .get(name)
                    .cloned()
                    .unwrap_or(HeaderValue::from_static(""))
            };
            let (kind, cache) = (header(header::CONTENT_TYPE), header(header::CACHE_CONTROL));
            let text = |value: HeaderValue| value.to_str().unwrap().to_owned();
            (response.status().as_u16(), text(kind), text(cache))
        };
        let page = (200, "text/html".to_owned(), "no-cache".to_owned());
        for path in [
            "/",
            "/repos/a/b",
            "/assets/none.js",
            "/../Cargo.toml",
            "/%2e%2e/Cargo.toml",
        ] {
            assert_eq!(ask("GET", path).await, page, "{path}");
        }
        let script = Pages::iter().find(|path| path.ends_with(".js")).unwrap();
        let (status, kind, cache) = ask("GET", &format!("/{script}")).await;
        assert!(status == 200 && kind.contains("javascript") && cache.contains("immutable"));
        assert_eq!(ask("POST", "/").await.0, 405);
        assert!(ask("GET", "/api/x").await.1.starts_with("text/plain"));
    }
}
