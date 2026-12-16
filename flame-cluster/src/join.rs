//! Read only the selected Flame's configured enrollment credential source.
use crate::{
    AppState,
    connection::{ApiError, validate_connection_id},
};
use axum::{Json, extract::State, http::StatusCode};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, Ipv6Addr};

fn unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(
            json!({"error":"A current node join command is unavailable. Check the console join Secret configuration and refresh."}),
        ),
    )
}

struct Join {
    endpoint: String,
    token: String,
    expires_at: String,
}

// Everything copied into the shell command must match the installer grammar.
fn valid_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    if port.len() > 5
        || !port.bytes().all(|b| b.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|p| p > 0)
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host
            .to_ascii_lowercase()
            .split('.')
            .all(|label| validate_connection_id(label).is_ok())
}

// Check the Secret's scope locally. The operator identifies the Flame by token.
fn join_authority<'a>(endpoint: &'a str, state: &AppState) -> Option<&'a str> {
    let (authority, scope) = endpoint.split_once('/')?;
    let (namespace, cluster) = scope.split_once('/')?;
    let valid = valid_authority(authority)
        && validate_connection_id(namespace).is_ok()
        && cluster.len() <= 32
        && validate_connection_id(cluster).is_ok()
        && state.namespace.as_deref().is_none_or(|ns| ns == namespace)
        && state.name.as_deref().is_none_or(|name| name == cluster)
        && state
            .join_namespace
            .as_deref()
            .is_none_or(|ns| ns == namespace)
        && state
            .join_secret
            .as_deref()
            .is_none_or(|name| name.strip_suffix("-join") == Some(cluster));
    valid.then_some(authority)
}

pub(crate) async fn command(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let join = if let (Some(client), Some(namespace), Some(name)) = (
        &state.kube_client,
        &state.join_namespace,
        &state.join_secret,
    ) {
        let secrets: kube::Api<k8s_openapi::api::core::v1::Secret> =
            kube::Api::namespaced(client.clone(), namespace);
        let secret = tokio::time::timeout(std::time::Duration::from_secs(12), secrets.get(name))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
        let mut data = secret.data.ok_or_else(unavailable)?;
        let mut field = |key: &str| {
            let value = data.remove(key).ok_or_else(unavailable)?;
            String::from_utf8(value.0).map_err(|_| unavailable())
        };
        Join {
            endpoint: field("endpoint")?,
            token: field("token")?,
            expires_at: field("expiresAt")?,
        }
    } else {
        read_files(&state).await?
    };
    let authority = join_authority(join.endpoint.trim(), &state).ok_or_else(unavailable)?;
    let token = join.token.trim();
    let expires_at =
        DateTime::parse_from_rfc3339(join.expires_at.trim()).map_err(|_| unavailable())?;
    if token.len() != 22
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        || expires_at <= Utc::now()
    {
        return Err(unavailable());
    }
    Ok(Json(json!({
        "command": format!("curl -fsSL https://xflops.io/cluster/setup.sh | sudo sh -s -- --join '{authority}' --token '{token}'"),
        "expiresAt": expires_at.to_rfc3339(),
    })))
}

async fn read_files(state: &AppState) -> Result<Join, ApiError> {
    use tokio::fs::{canonicalize, read_to_string};
    let (Some(token_file), Some(expiry_file)) = (&state.join_token_file, &state.join_expiry_file)
    else {
        return Err(unavailable());
    };
    // Pin all three projected Secret files to one generation during atomic rotation.
    let (token, expiry, endpoint) = tokio::try_join!(
        canonicalize(token_file),
        canonicalize(expiry_file),
        canonicalize(token_file.with_file_name("endpoint")),
    )
    .map_err(|_| unavailable())?;
    if endpoint.parent() != token.parent() || expiry.parent() != token.parent() {
        return Err(unavailable());
    }
    let (token, expires_at, endpoint) = tokio::try_join!(
        read_to_string(token),
        read_to_string(expiry),
        read_to_string(endpoint),
    )
    .map_err(|_| unavailable())?;
    Ok(Join {
        endpoint,
        token,
        expires_at,
    })
}
