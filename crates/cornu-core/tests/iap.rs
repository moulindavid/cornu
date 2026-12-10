use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cornu_core::{Auth, ClientOptions, GoogleIap, HttpClient, IapHeader, Method, Request};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn jwt(email: &str) -> String {
    let claims = format!(r#"{{"exp":4102444800,"email":"{email}","aud":"x"}}"#);
    format!(
        "{}.{}.signature",
        URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#),
        URL_SAFE_NO_PAD.encode(claims)
    )
}

fn user(server: &MockServer) -> serde_json::Value {
    serde_json::json!({
        "type": "authorized_user",
        "client_id": "gcloud-client",
        "client_secret": "gcloud-secret",
        "refresh_token": "refresh-1",
        "token_uri": format!("{}/token", server.uri()),
    })
}

fn credentials(dir: &tempfile::TempDir, value: &serde_json::Value) -> PathBuf {
    let path = dir.path().join("application_default_credentials.json");
    std::fs::write(&path, value.to_string()).unwrap();
    path
}

fn client(config: GoogleIap) -> HttpClient {
    HttpClient::new(&ClientOptions {
        iap: Some(config),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn the_gcloud_login_signs_iap_hosts_next_to_the_request_auth() {
    let server = MockServer::start().await;
    let token = jwt("ada@example.com");
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=refresh-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"access_token": "access-1", "id_token": token, "expires_in": 3599}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/api"))
        .and(header(
            "proxy-authorization",
            format!("Bearer {token}").as_str(),
        ))
        .and(header("authorization", "Bearer keycloak"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let client = client(GoogleIap {
        hosts: vec!["127.0.0.1".into()],
        credentials: Some(credentials(&dir, &user(&server))),
        ..Default::default()
    });
    let request =
        Request::new(Method::Get, format!("{}/api", server.uri())).with_auth(Auth::Bearer {
            token: "keycloak".into(),
        });
    for _ in 0..2 {
        assert_eq!(client.send(&request).await.unwrap().status, 200);
    }
    let checked = client
        .iap_token(&GoogleIap {
            credentials: Some(dir.path().join("application_default_credentials.json")),
            hosts: vec!["127.0.0.1".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(checked.email.as_deref(), Some("ada@example.com"));
}

#[tokio::test]
async fn other_hosts_and_headers_set_by_hand_are_left_alone() {
    let server = MockServer::start().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(path("/api"))
        .and(header("proxy-authorization", "Bearer by-hand"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(path("/open"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let iap = |hosts: &str| GoogleIap {
        hosts: vec![hosts.into()],
        credentials: Some(credentials(&dir, &user(&server))),
        ..Default::default()
    };
    let elsewhere = client(iap("api.example.com"));
    let response = elsewhere
        .send(&Request::new(Method::Get, format!("{}/open", server.uri())))
        .await
        .unwrap();
    assert_eq!(response.status, 204);
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("proxy-authorization").is_none());

    let manual = client(iap("127.0.0.1"));
    let request = Request::new(Method::Get, format!("{}/api", server.uri()))
        .with_header("Proxy-Authorization", "Bearer by-hand");
    assert_eq!(manual.send(&request).await.unwrap().status, 200);
}

#[tokio::test]
async fn an_impersonated_service_account_gets_a_token_for_the_audience() {
    let server = MockServer::start().await;
    let token = jwt("deploy@project.iam.gserviceaccount.com");
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"access_token": "access-1"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/v1/projects/-/serviceAccounts/deploy@project.iam.gserviceaccount.com:generateIdToken",
        ))
        .and(header("authorization", "Bearer access-1"))
        .and(body_string_contains(
            "\"audience\":\"iap-client.apps.googleusercontent.com\"",
        ))
        .and(body_string_contains("\"includeEmail\":true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"token": token})))
        .mount(&server)
        .await;
    Mock::given(path("/api"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let adc = serde_json::json!({
        "type": "impersonated_service_account",
        "service_account_impersonation_url": format!(
            "{}/v1/projects/-/serviceAccounts/deploy@project.iam.gserviceaccount.com:generateAccessToken",
            server.uri()
        ),
        "source_credentials": user(&server),
    });
    let client = client(GoogleIap {
        hosts: vec!["*".into()],
        header: IapHeader::Authorization,
        audience: "iap-client.apps.googleusercontent.com".into(),
        credentials: Some(credentials(&dir, &adc)),
        ..Default::default()
    });
    let response = client
        .send(&Request::new(Method::Get, format!("{}/api", server.uri())))
        .await
        .unwrap();
    assert_eq!(response.status, 200);
}

#[tokio::test]
async fn failures_say_how_to_fix_them() {
    let server = MockServer::start().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            serde_json::json!({"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let error = |config: GoogleIap| {
        let request = Request::new(Method::Get, format!("{}/api", server.uri()));
        async move {
            client(GoogleIap {
                hosts: vec!["*".into()],
                ..config
            })
            .send(&request)
            .await
            .unwrap_err()
            .to_string()
        }
    };

    let missing = error(GoogleIap {
        credentials: Some(dir.path().join("nope.json")),
        ..Default::default()
    })
    .await;
    assert!(
        missing.starts_with("Google IAP: could not read"),
        "{missing}"
    );
    assert!(
        missing.contains("gcloud auth application-default login"),
        "{missing}"
    );

    let expired = error(GoogleIap {
        credentials: Some(credentials(&dir, &user(&server))),
        ..Default::default()
    })
    .await;
    assert!(
        expired.contains("the gcloud login has expired"),
        "{expired}"
    );

    let key = error(GoogleIap {
        credentials: Some(credentials(
            &dir,
            &serde_json::json!({"type": "service_account", "private_key": "x"}),
        )),
        ..Default::default()
    })
    .await;
    assert!(
        key.contains("service account keys are not supported"),
        "{key}"
    );
}

#[tokio::test]
async fn a_redirect_to_the_google_sign_in_page_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"access_token": "a", "id_token": jwt("ada@example.com"), "expires_in": 3599}),
        ))
        .mount(&server)
        .await;
    Mock::given(path("/api"))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=iap",
        ))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let client = HttpClient::new(&ClientOptions {
        follow_redirects: false,
        iap: Some(GoogleIap {
            hosts: vec!["127.0.0.1".into()],
            credentials: Some(credentials(&dir, &user(&server))),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let request = Request::new(Method::Get, format!("{}/api", server.uri()));
    let error = client.send(&request).await.unwrap_err().to_string();
    assert!(error.contains("IAP refused the token"), "{error}");
}
