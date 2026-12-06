use jsonwebtoken::{DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tonic::{Request, Status, metadata::MetadataMap, service::Interceptor};
use tracing::{error, info, warn};

const CLIENT_ID: &str = "rusty-client";
const PERIODIC_REFRESH: Duration = Duration::from_hours(1);
const MIN_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,
    pub preferred_username: Option<String>,
    pub email: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

impl Claims {
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.roles.contains(&"admin".to_owned()) || self.roles.contains(&"rauthy_admin".to_owned())
    }
}

#[derive(Clone)]
pub struct AuthInterceptor {
    pub jwks: Arc<RwLock<JwkSet>>,
    pub issuer: String,
    pub refresh_tx: mpsc::Sender<()>,
}

/// Fetches the JWKS key set from Rauthy.
///
/// # Errors
///
/// Returns an error if Rauthy is unreachable, returns a non-success HTTP status,
/// or if the response body cannot be parsed as a valid `JwkSet`.
pub async fn fetch_jwks(client: &reqwest::Client, jwks_url: &str) -> Result<JwkSet, String> {
    client
        .get(jwks_url)
        .send()
        .await
        .map_err(|e| format!("Unable to reach Rauthy: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Rauthy returned HTTP error: {e}"))?
        .json::<JwkSet>()
        .await
        .map_err(|e| format!("JWKS parsing error: {e}"))
}

pub fn spawn_jwks_refresher(
    jwks: Arc<RwLock<JwkSet>>,
    jwks_url: String,
    client: reqwest::Client,
) -> mpsc::Sender<()> {
    let (refresh_tx, mut refresh_rx) = mpsc::channel::<()>(1);

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PERIODIC_REFRESH);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        let mut last_refresh = Instant::now();

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    info!("Periodic JWKS refresh from Rauthy...");
                }
                msg = refresh_rx.recv() => {
                    if msg.is_none() {
                        break;
                    }
                    if last_refresh.elapsed() < MIN_REFRESH_COOLDOWN {
                        continue;
                    }
                    warn!("Unknown KID detected, refreshing JWKS from Rauthy...");
                }
            }

            last_refresh = Instant::now();

            match fetch_jwks(&client, &jwks_url).await {
                Ok(new_jwks) => match jwks.write() {
                    Ok(mut guard) => {
                        *guard = new_jwks;
                        info!("JWKS successfully updated");
                    }
                    Err(e) => error!("JWKS lock poisoned: {e}"),
                },
                Err(e) => {
                    error!("Failed to refresh JWKS (keeping cached keys): {e}");
                }
            }
        }
    });

    refresh_tx
}

impl Interceptor for AuthInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let Ok(token) = extract_token(request.metadata()) else {
            return Ok(request);
        };

        let header =
            decode_header(&token).map_err(|_| Status::unauthenticated("Invalid token header"))?;

        let kid = header
            .kid
            .ok_or_else(|| Status::unauthenticated("Token without key identifier (KID)"))?;

        let decoding_key = {
            let jwks = self
                .jwks
                .read()
                .map_err(|_| Status::internal("Internal error while accessing key cache"))?;

            if let Some(jwk) = jwks.find(&kid) {
                DecodingKey::from_jwk(jwk)
                    .map_err(|_| Status::internal("Internal error while reading the key"))?
            } else {
                let _ = self.refresh_tx.try_send(());
                return Err(Status::unauthenticated(
                    "Public key not found for this token",
                ));
            }
        };

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(std::slice::from_ref(&self.issuer));
        validation.set_audience(&[CLIENT_ID]);

        let token_data = decode::<Claims>(&token, &decoding_key, &validation)
            .map_err(|e| Status::unauthenticated(format!("Invalid or expired token: {e}")))?;

        request.extensions_mut().insert(token_data.claims);

        Ok(request)
    }
}

fn extract_token(metadata: &MetadataMap) -> Result<String, Status> {
    let auth_header = metadata
        .get("authorization")
        .ok_or_else(|| Status::unauthenticated("Missing 'Authorization' header"))?;

    let auth_str = auth_header
        .to_str()
        .map_err(|_| Status::unauthenticated("Malformed 'Authorization' header"))?;

    let token = auth_str
        .strip_prefix("Bearer ")
        .ok_or_else(|| Status::unauthenticated("Incorrect 'Bearer' format"))?;

    Ok(token.to_owned())
}
