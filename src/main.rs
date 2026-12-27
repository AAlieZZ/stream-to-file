use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    BoxError, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::{Stream, TryStreamExt};
use serde::Deserialize;
use std::{io, path::Component, pin::pin};
use subtle::ConstantTimeEq;
use tokio::{
    fs::File,
    io::{AsyncWriteExt, BufWriter},
};
use tokio_util::io::StreamReader;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const UPLOADS_DIRECTORY: &str = "uploads";
const DEFAULT_USER: &str = "admin";
const DEFAULT_PASS: &str = "changeme";

#[derive(Clone, Copy)]
struct AppState {
    expected_auth: &'static str,
    uploads_dir: &'static std::path::Path,
}

#[derive(Deserialize)]
struct UploadQuery {
    dir: Option<String>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("{}=debug", env!("CARGO_CRATE_NAME")).into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let user = std::env::var("UPLOAD_USER").unwrap_or_else(|_| DEFAULT_USER.to_owned());
    let pass = match std::env::var("UPLOAD_PASS") {
        Ok(p) => p,
        Err(_) => {
            tracing::warn!(
                "UPLOAD_PASS not set; using default credentials ({DEFAULT_USER}/{DEFAULT_PASS})"
            );
            DEFAULT_PASS.to_owned()
        }
    };

    // save files to a separate directory to not override files in the current directory
    tokio::fs::create_dir_all(UPLOADS_DIRECTORY)
        .await
        .expect("failed to create `uploads` directory");

    let state = AppState {
        expected_auth: Box::leak(encode_basic_auth(&user, &pass).into_boxed_str()),
        uploads_dir: std::path::Path::new(UPLOADS_DIRECTORY),
    };

    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000")
        .await
        .unwrap();
    tracing::debug!("listening on {}", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}

fn encode_basic_auth(user: &str, pass: &str) -> String {
    format!("Basic {}", BASE64.encode(format!("{user}:{pass}")))
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/uploads", get(show_form).post(accept_form))
        .layer(DefaultBodyLimit::disable())
        .route("/file/{file_name}", post(save_request_body))
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state, basic_auth))
        .with_state(state)
}

async fn basic_auth(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| bool::from(v.as_bytes().ct_eq(state.expected_auth.as_bytes())))
        .unwrap_or(false);

    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"Upload\""),
            )],
            "Unauthorized",
        )
            .into_response()
    }
}

// Handler that streams the request body to a file.
//
// POST'ing to `/file/foo.txt` will create a file called `foo.txt`.
// Optionally pass `?dir=sub/folder` to save inside a subdirectory.
async fn save_request_body(
    State(state): State<AppState>,
    Path(file_name): Path<String>,
    Query(query): Query<UploadQuery>,
    request: Request,
) -> Result<(), (StatusCode, String)> {
    stream_to_file(
        state.uploads_dir,
        query.dir.as_deref(),
        &file_name,
        request.into_body().into_data_stream(),
    )
    .await
}

// Handler that returns HTML for a multipart form.
async fn show_form() -> Html<&'static str> {
    Html(
        r#"
        <!doctype html>
        <html>
            <head>
                <title>Upload something!</title>
            </head>
            <body>
                <form action="/uploads" method="post" enctype="multipart/form-data">
                    <div>
                        <label>
                            Subdirectory (optional):
                            <input type="text" name="dir" placeholder="e.g. docs/2026">
                        </label>
                    </div>
                    <div>
                        <label>
                            Upload file:
                            <input type="file" name="file" multiple>
                        </label>
                    </div>
                    <div>
                        <input type="submit" value="Upload files">
                    </div>
                </form>
            </body>
        </html>
        "#,
    )
}

// Handler that accepts a multipart form upload and streams each field to a file.
async fn accept_form(
    State(state): State<AppState>,
    Query(query): Query<UploadQuery>,
    mut multipart: Multipart,
) -> Result<Redirect, (StatusCode, String)> {
    let mut sub_dir = query.dir;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|err| (StatusCode::BAD_REQUEST, err.to_string()))?
    {
        if field.name() == Some("dir") && field.file_name().is_none() {
            let text = field
                .text()
                .await
                .map_err(|err| (StatusCode::BAD_REQUEST, err.to_string()))?;
            let trimmed = text.trim();
            sub_dir = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
            continue;
        }

        let file_name = if let Some(file_name) = field.file_name() {
            file_name.to_owned()
        } else {
            continue;
        };

        stream_to_file(state.uploads_dir, sub_dir.as_deref(), &file_name, field).await?;
    }

    Ok(Redirect::to("/uploads"))
}

// Save a `Stream` to a file
async fn stream_to_file<S, E>(
    base_dir: &std::path::Path,
    sub_dir: Option<&str>,
    path: &str,
    stream: S,
) -> Result<(), (StatusCode, String)>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: Into<BoxError>,
{
    if !path_is_valid(path) {
        return Err((StatusCode::BAD_REQUEST, "Invalid path".to_owned()));
    }

    let target_dir = match sub_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => {
            if !subdir_is_valid(dir) {
                return Err((StatusCode::BAD_REQUEST, "Invalid directory".to_owned()));
            }
            base_dir.join(dir)
        }
        None => base_dir.to_path_buf(),
    };

    async {
        // Convert the stream into an `AsyncRead`.
        let body_with_io_error = stream.map_err(io::Error::other);
        let mut body_reader = pin!(StreamReader::new(body_with_io_error));

        // Ensure target directory exists and create the file. `File` implements `AsyncWrite`.
        tokio::fs::create_dir_all(&target_dir).await?;
        let path = target_dir.join(path);
        let mut file = BufWriter::new(File::create(path).await?);

        // Copy the body into the file and flush the buffer.
        tokio::io::copy(&mut body_reader, &mut file).await?;
        file.flush().await?;

        Ok::<_, io::Error>(())
    }
    .await
    .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))
}

// to prevent directory traversal attacks we ensure the path consists of exactly one normal
// component
fn path_is_valid(path: &str) -> bool {
    let path = std::path::Path::new(path);
    let mut components = path.components().peekable();

    if let Some(first) = components.peek() {
        if !matches!(first, Component::Normal(_)) {
            return false;
        }
    }

    components.count() == 1
}

// allow one or more normal path components for optional subdirectories (rejects `..`, `.`, `/`, `\`)
fn subdir_is_valid(dir: &str) -> bool {
    if dir.is_empty() || dir.contains('\\') {
        return false;
    }

    let mut count = 0;
    for component in std::path::Path::new(dir).components() {
        if !matches!(component, Component::Normal(_)) {
            return false;
        }
        count += 1;
    }

    count > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn test_app(dir: PathBuf) -> Router {
        build_router(AppState {
            expected_auth: Box::leak(encode_basic_auth("testuser", "testpass").into_boxed_str()),
            uploads_dir: Box::leak(dir.into_boxed_path()),
        })
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "axum_stream_to_file_test_{}_{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_paths_and_subdirs() {
        assert!(path_is_valid("hello.txt"));
        assert!(!path_is_valid("../hello.txt"));
        assert!(!path_is_valid("/etc/passwd"));
        assert!(!path_is_valid("a/b.txt"));
        assert!(!path_is_valid(""));

        assert!(subdir_is_valid("photos"));
        assert!(subdir_is_valid("photos/2026/dec"));
        assert!(!subdir_is_valid(""));
        assert!(!subdir_is_valid("/abs/path"));
        assert!(!subdir_is_valid("../escape"));
        assert!(!subdir_is_valid("a/../b"));
        assert!(!subdir_is_valid("."));
        assert!(!subdir_is_valid("./a"));
        assert!(!subdir_is_valid("a\\b"));
    }

    #[tokio::test]
    async fn rejects_missing_and_wrong_auth() {
        let dir = temp_dir("auth");
        let app = test_app(dir.clone());

        // Missing auth on GET /
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Basic realm=\"Upload\""
        );

        // Wrong password on POST /file/a.txt
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/file/a.txt")
                    .header(header::AUTHORIZATION, encode_basic_auth("testuser", "wrong"))
                    .body(Body::from("secret"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(!dir.join("a.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn allows_get_form_with_valid_auth() {
        let dir = temp_dir("get_form");
        let app = test_app(dir.clone());

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(
                        header::AUTHORIZATION,
                        encode_basic_auth("testuser", "testpass"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn streams_raw_body_to_root_and_subdir() {
        let dir = temp_dir("raw_upload");
        let app = test_app(dir.clone());
        let auth = encode_basic_auth("testuser", "testpass");

        // Default root directory
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/file/root.txt")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::from("hello root"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(dir.join("root.txt")).unwrap(),
            "hello root"
        );

        // Nested optional subdirectory
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/file/nested.txt?dir=2026/logs")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::from("hello nested"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(dir.join("2026/logs/nested.txt")).unwrap(),
            "hello nested"
        );

        // Traversal attempt in dir query
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/file/evil.txt?dir=../outside")
                    .header(header::AUTHORIZATION, &auth)
                    .body(Body::from("nope"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(!dir.parent().unwrap().join("outside/evil.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn streams_multipart_form_with_and_without_subdir() {
        let dir = temp_dir("multipart");
        let app = test_app(dir.clone());
        let auth = encode_basic_auth("testuser", "testpass");
        let boundary = "----TestBoundary123";

        // 1. With optional `dir` field
        let body = format!(
            "--{b}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             sub/folder\r\n\
             --{b}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             multipart content A\r\n\
             --{b}--\r\n",
            b = boundary
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::AUTHORIZATION, &auth)
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/folder/a.txt")).unwrap(),
            "multipart content A"
        );

        // 2. With empty `dir` field (falls back to root)
        let body_root = format!(
            "--{b}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             \r\n\
             --{b}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"b.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             multipart content B\r\n\
             --{b}--\r\n",
            b = boundary
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::AUTHORIZATION, &auth)
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body_root))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "multipart content B"
        );

        // 3. Invalid traversal in multipart `dir` field
        let body_evil = format!(
            "--{b}\r\n\
             Content-Disposition: form-data; name=\"dir\"\r\n\r\n\
             ../../etc\r\n\
             --{b}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"evil.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             bad\r\n\
             --{b}--\r\n",
            b = boundary
        );

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::AUTHORIZATION, &auth)
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body_evil))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
