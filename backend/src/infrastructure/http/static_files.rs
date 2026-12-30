use std::{
    io,
    path::{Path, PathBuf},
};

use axum::{
    http::{header::CACHE_CONTROL, HeaderValue, Response},
    Router,
};
use futures_util::{future::MapErr, TryFutureExt};
use tower_http::{
    services::{
        fs::{Backend, DefaultServeDirFallback, TokioBackend},
        ServeDir, ServeFile,
    },
    set_header::SetResponseHeaderLayer,
};

use super::AppState;

/// Vite puts a content hash in every file name under `assets/`, so a given
/// URL never changes content and can be cached for good.
const IMMUTABLE: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");
/// `index.html` (and every SPA route that falls back to it) names the current
/// bundle, so browsers must revalidate it; otherwise they keep running the
/// previous release after a deploy.
const REVALIDATE: HeaderValue = HeaderValue::from_static("no-cache");

pub fn router() -> Router<AppState> {
    file_router(Path::new("frontend/dist"), Path::new("static"))
}

/// Serves the files in `static_dir` under `/static`, and the built frontend in
/// `dist`: hashed assets with a long cache lifetime, everything else (the SPA
/// shell) revalidated on every load.
fn file_router<S: Clone + Send + Sync + 'static>(dist: &Path, static_dir: &Path) -> Router<S> {
    // Only successful responses are cacheable: a missing asset must not be
    // remembered as missing for a year.
    let assets = serve_dir(&dist.join("assets"));
    let spa_fallback = serve_dir(dist).fallback(ServeFile::new(dist.join("index.html")));

    Router::new()
        .nest_service("/assets", assets)
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            |res: &Response<_>| res.status().is_success().then_some(IMMUTABLE),
        ))
        .fallback_service(spa_fallback)
        .layer(SetResponseHeaderLayer::if_not_present(
            CACHE_CONTROL,
            REVALIDATE,
        ))
        .nest_service("/static", serve_dir(static_dir))
}

fn serve_dir(path: &Path) -> ServeDir<DefaultServeDirFallback, Disk> {
    ServeDir::with_backend(path, Disk)
}

/// The file system, except that a path too long to name a file is not found.
/// `ServeDir` answers 500 and logs an error for the operating system's own
/// error, so any client could fill the log with long URLs.
#[derive(Clone)]
struct Disk;

type NotFoundIfTooLong<F> = MapErr<F, fn(io::Error) -> io::Error>;

impl Backend for Disk {
    type File = <TokioBackend as Backend>::File;
    type Metadata = <TokioBackend as Backend>::Metadata;
    type OpenFuture = NotFoundIfTooLong<<TokioBackend as Backend>::OpenFuture>;
    type MetadataFuture = NotFoundIfTooLong<<TokioBackend as Backend>::MetadataFuture>;

    fn open(&self, path: PathBuf) -> Self::OpenFuture {
        TokioBackend.open(path).map_err(not_found_if_too_long)
    }

    fn metadata(&self, path: PathBuf) -> Self::MetadataFuture {
        TokioBackend.metadata(path).map_err(not_found_if_too_long)
    }
}

fn not_found_if_too_long(err: io::Error) -> io::Error {
    match err.kind() {
        io::ErrorKind::InvalidFilename => io::Error::new(io::ErrorKind::NotFound, err),
        _ => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// A throwaway `dist` with an index, one hashed asset and a `static`
    /// directory.
    fn dist() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spa-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::create_dir_all(dir.join("static")).unwrap();
        std::fs::write(dir.join("index.html"), "<html></html>").unwrap();
        std::fs::write(dir.join("assets/index-abc123.js"), "console.log(1)").unwrap();
        dir
    }

    async fn get(dir: &Path, uri: &str) -> (StatusCode, Option<String>) {
        let res = file_router::<()>(dir, &dir.join("static"))
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let cache = res
            .headers()
            .get(CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_string());
        (res.status(), cache)
    }

    #[tokio::test]
    async fn hashed_assets_are_cached_for_good() {
        let dir = dist();
        assert_eq!(
            get(&dir, "/assets/index-abc123.js").await,
            (
                StatusCode::OK,
                Some("public, max-age=31536000, immutable".to_string())
            )
        );
    }

    #[tokio::test]
    async fn missing_asset_is_not_cached_as_immutable() {
        let dir = dist();
        let (status, cache) = get(&dir, "/assets/gone-999.js").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_ne!(
            cache.as_deref(),
            Some("public, max-age=31536000, immutable")
        );
    }

    #[tokio::test]
    async fn index_and_spa_routes_are_revalidated() {
        let dir = dist();
        for uri in ["/", "/index.html", "/members", "/email-templates"] {
            let (status, cache) = get(&dir, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(cache.as_deref(), Some("no-cache"), "{uri}");
        }
    }

    /// One byte longer than a file name can be.
    fn too_long_name() -> String {
        "a".repeat(256)
    }

    #[tokio::test]
    async fn too_long_spa_route_gets_the_spa_shell() {
        let dir = dist();
        let uri = format!("/{}", too_long_name());
        assert_eq!(
            get(&dir, &uri).await,
            (StatusCode::OK, Some("no-cache".to_string()))
        );
    }

    #[tokio::test]
    async fn too_long_asset_name_is_not_found() {
        let dir = dist();
        let uri = format!("/assets/{}", too_long_name());
        assert_eq!(get(&dir, &uri).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn too_long_static_file_name_is_not_found() {
        let dir = dist();
        let uri = format!("/static/{}", too_long_name());
        assert_eq!(get(&dir, &uri).await.0, StatusCode::NOT_FOUND);
    }
}
