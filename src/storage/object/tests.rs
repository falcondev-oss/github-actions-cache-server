use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::put;

use super::*;

const TIMEOUT: Duration = Duration::from_millis(500);

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    drop(tokio::spawn(
        async move { axum::serve(listener, app).await },
    ));
    url
}

async fn upload(url: &str, body: ByteStream) -> Result<()> {
    let request = reqwest::Client::new().put(url);
    tokio::time::timeout(
        Duration::from_secs(5),
        upload_watched(request, body, Some(TIMEOUT)),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_slow_but_progressing_upload_does_not_time_out() {
    let url = serve(axum::Router::new().route("/", put(|_: Bytes| async {}))).await;
    // Four times the timeout in total, never silent for half of it.
    let body = stream::iter(0..8)
        .then(|_| async {
            tokio::time::sleep(TIMEOUT / 4).await;
            Ok(Bytes::from_static(b"chunk"))
        })
        .boxed();
    upload(&url, body).await.unwrap();
}

#[tokio::test]
async fn a_stalled_error_body_times_out() {
    let url = serve(axum::Router::new().route(
        "/",
        put(|| async {
            let body = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"x")) })
                .chain(stream::pending());
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(CONTENT_LENGTH, 1000)
                .body(Body::from_stream(body))
                .unwrap()
        }),
    ))
    .await;
    let body = stream::once(async { Ok(Bytes::from_static(b"data")) }).boxed();
    assert!(upload(&url, body).await.is_err());
}

#[tokio::test]
async fn oss_signs_virtual_hosted_urls_with_only_the_host_header() {
    for (public, host) in [
        ("", "cache.s3.oss-cn-hangzhou-internal.aliyuncs.com"),
        ("true", "cache.s3.oss-cn-hangzhou.aliyuncs.com"),
    ] {
        let config = crate::config::Config::from_vars(
            [
                ("API_BASE_URL", "http://localhost"),
                ("STORAGE_DRIVER", "oss"),
                ("STORAGE_OSS_BUCKET", "cache"),
                ("STORAGE_OSS_REGION", "cn-hangzhou"),
                ("STORAGE_OSS_PUBLIC_ENDPOINT", public),
                ("OSS_ACCESS_KEY_ID", "access"),
                ("OSS_ACCESS_KEY_SECRET", "secret"),
                ("OSS_SECURITY_TOKEN", "temporary+/="),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        )
        .unwrap();
        let StorageConfig::Oss(oss) = config.storage else {
            panic!("expected OSS")
        };
        let store = oss_store(&oss).unwrap();
        for method in [Method::GET, Method::PUT] {
            let url = store
                .signed_url(
                    method,
                    &Path::from("gh-actions-cache/id/merged"),
                    Duration::from_secs(600),
                )
                .await
                .unwrap();
            assert_eq!(url.scheme(), "https");
            assert_eq!(url.host_str(), Some(host));
            assert_eq!(url.path(), "/gh-actions-cache/id/merged");
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["X-Amz-Algorithm"], "AWS4-HMAC-SHA256");
            assert!(query["X-Amz-Credential"].ends_with("/cn-hangzhou/s3/aws4_request"));
            assert_eq!(query["X-Amz-Security-Token"], "temporary+/=");
            assert_eq!(query["X-Amz-SignedHeaders"], "host");
            assert_eq!(query["X-Amz-Expires"], "600");
        }
    }
}
