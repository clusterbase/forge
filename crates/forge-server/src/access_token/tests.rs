use std::{
    error::Error,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use wiremock::{Mock, ResponseTemplate, matchers::path};

use super::*;
use crate::test_tokens::{TEST_AUDIENCE, jwks_server, sign};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn claims(issuer: &str) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(
        json!({"iss":issuer,"sub":"user","aud":TEST_AUDIENCE,"exp":now + 300,"client_id":"cli","scope":"openid"}),
    )
}

#[test]
fn signed_tokens_enforce_identity_and_api_audience() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = jwks_server().await;
            let verifier = AccessTokenVerifier::new(
                &server.uri(),
                TEST_AUDIENCE,
                &format!("{}/.well-known/jwks.json", server.uri()),
            )?;
            let good = claims(&server.uri())?;
            assert_eq!(verifier.verify(&sign(&good, false)?).await?.subject, "user");
            for (field, value) in [
                ("iss", json!("https://other.invalid")),
                ("aud", json!("browser-client")),
                ("exp", json!(1)),
                ("sub", json!("")),
                ("typ", json!("ID")),
                ("scope", json!([1])),
                ("nbf", json!(9_999_999_999_u64)),
            ] {
                let mut invalid = good.clone();
                invalid[field] = value;
                assert!(
                    matches!(
                        verifier.verify(&sign(&invalid, false)?).await,
                        Err(AuthError::Rejected)
                    ),
                    "accepted invalid {field}"
                );
            }
            let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
            header.kid = Some("forge-test".to_owned());
            let wrong_key = jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!(
                "../../tests/fixtures/access-token-rotated.pem"
            ))?;
            let forged = jsonwebtoken::encode(&header, &good, &wrong_key)?;
            assert!(matches!(
                verifier.verify(&forged).await,
                Err(AuthError::Rejected)
            ));
            for field in ["iss", "aud", "exp", "sub"] {
                let mut invalid = good.clone();
                invalid
                    .as_object_mut()
                    .ok_or("not an object")?
                    .remove(field);
                assert!(matches!(
                    verifier.verify(&sign(&invalid, false)?).await,
                    Err(AuthError::Rejected)
                ));
            }
            assert!(matches!(
                verifier.verify(&"x".repeat(8193)).await,
                Err(AuthError::Rejected)
            ));
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .ok_or("missing requests")?
                    .len(),
                1
            );
            Ok(())
        })
}

#[test]
fn rotation_replaces_keys_and_unknown_tokens_do_not_amplify_fetches() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = jwks_server().await;
            let verifier = AccessTokenVerifier::new(
                &server.uri(),
                TEST_AUDIENCE,
                &format!("{}/.well-known/jwks.json", server.uri()),
            )?;
            let claims = claims(&server.uri())?;
            let old = sign(&claims, false)?;
            let rotated = sign(&claims, true)?;
            verifier.verify(&old).await?;
            for _ in 0..20 {
                assert!(matches!(
                    verifier.verify(&rotated).await,
                    Err(AuthError::Rejected)
                ));
            }
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .ok_or("missing requests")?
                    .len(),
                1
            );
            server.reset().await;
            Mock::given(path("/.well-known/jwks.json"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    include_str!("../../tests/fixtures/jwks-rotated.json"),
                    "application/json",
                ))
                .mount(&server)
                .await;
            verifier.keys.lock().await.attempted = None;
            verifier.verify(&rotated).await?;
            assert!(matches!(
                verifier.verify(&old).await,
                Err(AuthError::Rejected)
            ));
            Ok(())
        })
}

#[test]
fn provider_errors_remain_unavailable_and_responses_are_bounded() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = jwks_server().await;
            let verifier = AccessTokenVerifier::new(
                &server.uri(),
                TEST_AUDIENCE,
                &format!("{}/.well-known/jwks.json", server.uri()),
            )?;
            let token = sign(&claims(&server.uri())?, false)?;
            for response in [
                ResponseTemplate::new(503),
                ResponseTemplate::new(200).set_body_string("invalid json"),
                ResponseTemplate::new(200).set_body_json(json!({"keys":[]})),
                ResponseTemplate::new(200).set_body_string("x".repeat(MAX_JWKS_BYTES + 1)),
            ] {
                server.reset().await;
                Mock::given(path("/.well-known/jwks.json"))
                    .respond_with(response)
                    .mount(&server)
                    .await;
                verifier.keys.lock().await.attempted = None;
                assert!(matches!(
                    verifier.verify(&token).await,
                    Err(AuthError::Unavailable)
                ));
                assert!(matches!(
                    verifier.verify(&token).await,
                    Err(AuthError::Unavailable)
                ));
                assert_eq!(
                    server
                        .received_requests()
                        .await
                        .ok_or("missing requests")?
                        .len(),
                    1
                );
            }
            Ok(())
        })
}

#[test]
fn concurrent_cold_reads_share_keys_and_expired_keys_fail_closed() -> TestResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = jwks_server().await;
            let verifier = AccessTokenVerifier::new(
                &server.uri(),
                TEST_AUDIENCE,
                &format!("{}/.well-known/jwks.json", server.uri()),
            )?;
            let token = sign(&claims(&server.uri())?, false)?;
            for result in
                futures_util::future::join_all((0..16).map(|_| verifier.verify(&token))).await
            {
                result?;
            }
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .ok_or("missing requests")?
                    .len(),
                1
            );
            server.reset().await;
            Mock::given(path("/.well-known/jwks.json"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            verifier.verify(&token).await?;
            {
                let mut keys = verifier.keys.lock().await;
                keys.fetched = Some(Instant::now() - CACHE_TTL);
                keys.attempted = None;
            }
            assert!(matches!(
                verifier.verify(&token).await,
                Err(AuthError::Unavailable)
            ));
            assert!(matches!(
                verifier.verify(&token).await,
                Err(AuthError::Unavailable)
            ));
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .ok_or("missing requests")?
                    .len(),
                1
            );
            Ok(())
        })
}
