//! Short-lived, per-Flame credentials for the HTTPS enrollment endpoint.
use crate::{
    Error,
    api::FlameCluster,
    cluster::{self, Owner},
    digest,
    enrollment::CREDENTIAL_LABEL,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Api, Client, ResourceExt,
    api::{DeleteParams, Preconditions},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;

pub(crate) const JOIN_ID: &str = "flame.xflops.io/join-id";

/// A public routing hint. Only possession of the full random token authorizes a join.
pub(crate) fn join_id(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))[..32].to_owned()
}

pub const LIFETIME_SECONDS: i64 = 900;

#[derive(Clone)]
pub struct Service {
    pub namespace: String,
    pub host: Option<String>,
    pub port: u16,
    pub cert_hash: String,
}
impl Service {
    pub fn from_env(cert_hash: String) -> Result<Self, Error> {
        let port = std::env::var("JOIN_NODE_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|p| (30000..=32767).contains(p))
            .ok_or_else(|| Error::Invalid("JOIN_NODE_PORT must be in 30000..32767".into()))?;
        Ok(Self {
            namespace: std::env::var("OPERATOR_NAMESPACE")
                .map_err(|_| Error::Invalid("OPERATOR_NAMESPACE is required".into()))?,
            host: std::env::var("JOIN_HOST").ok().filter(|s| !s.is_empty()),
            port,
            cert_hash,
        })
    }

    pub fn endpoint(&self, cluster: &FlameCluster) -> Result<String, Error> {
        let api = cluster
            .spec
            .kubernetes_endpoint
            .as_deref()
            .ok_or_else(|| Error::Invalid("enrollment is disabled".into()))?;
        let api = flame_api::validation::kubernetes_endpoint(api)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let uri = api
            .parse::<axum::http::Uri>()
            .map_err(|_| Error::Invalid("invalid Kubernetes endpoint".into()))?;
        let host = self.host.as_deref().or(uri.host()).unwrap_or_default();
        if !valid_host(host) {
            return Err(Error::Invalid(
                "join host must be an IPv4 address, bracketed IPv6 address or DNS hostname".into(),
            ));
        }
        let namespace = cluster
            .namespace()
            .ok_or_else(|| Error::Invalid("cluster namespace is missing".into()))?;
        Ok(format!(
            "{host}:{}/{namespace}/{}",
            self.port,
            cluster.name_any()
        ))
    }
}

fn valid_host(host: &str) -> bool {
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|s| {
            !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub fn secret_name(cluster: &FlameCluster) -> String {
    format!("{}-join", cluster.name_any())
}

fn field<'a>(secret: &'a Secret, name: &str) -> Option<&'a str> {
    std::str::from_utf8(&secret.data.as_ref()?.get(name)?.0).ok()
}
fn timestamp(secret: &Secret, name: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(field(secret, name)?)
        .ok()
        .map(|date| date.with_timezone(&Utc))
}
fn expires(secret: &Secret) -> Option<DateTime<Utc>> {
    timestamp(secret, "expiresAt")
}
pub fn token_format(value: &str) -> bool {
    value.len() == 22
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn current_token<'a>(
    secret: &'a Secret,
    endpoint: &str,
    now: DateTime<Utc>,
) -> Option<&'a str> {
    let issued = timestamp(secret, "issuedAt")?;
    if field(secret, "endpoint")? != endpoint
        || now >= expires(secret)?
        || now < issued
        || now.signed_duration_since(issued).num_seconds() >= LIFETIME_SECONDS
    {
        return None;
    }
    let token = field(secret, "token").filter(|token| token_format(token))?;
    (secret.labels().get(JOIN_ID)? == &join_id(token)).then_some(token)
}

fn new_token() -> Result<String, Error> {
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

pub fn kubeconfig(
    namespace: &str,
    endpoint: &str,
    ca: &[u8],
    jwt: &str,
    context: &str,
) -> Result<String, Error> {
    let server = flame_api::validation::kubernetes_endpoint(endpoint)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    if ca.is_empty() || jwt.is_empty() {
        return Err(Error::Invalid(
            "Kubernetes CA and API token must be populated".into(),
        ));
    }
    Ok(serde_json::to_string(
        &json!({"apiVersion":"v1","kind":"Config",
        "clusters":[{"name":"flame","cluster":{"server":server,"certificate-authority-data":STANDARD.encode(ca)}}],
        "users":[{"name":"flmlet","user":{"token":jwt}}],
        "contexts":[{"name":context,"context":{"cluster":"flame","user":"flmlet","namespace":namespace}}],"current-context":context}),
    )?)
}

pub async fn ensure(
    client: Client,
    cluster: &FlameCluster,
    service: &Service,
) -> Result<(), Error> {
    let namespace = cluster.namespace().expect("namespaced cluster");
    let owner = Owner::of(cluster)?;
    let api = Api::<Secret>::namespaced(client.clone(), &namespace);
    let existing = api.get_opt(&secret_name(cluster)).await?;
    if let Some(secret) = &existing {
        let ownership = cluster::check_owner(&serde_json::to_value(secret)?, &owner, false);
        if cluster.spec.kubernetes_endpoint.is_none() && ownership.is_err() {
            // A disabled cluster has no claim on an unrelated Secret of the same name.
            return Ok(());
        }
        ownership?;
    }
    // Retire the former proxy credentials once, before replacing an old Secret.
    if existing
        .as_ref()
        .is_some_and(|s| field(s, "endpoint").is_none())
    {
        cleanup(client.clone(), cluster, service).await?;
    }
    if cluster.spec.kubernetes_endpoint.is_none() {
        if let Some(secret) = existing {
            api.delete(&secret_name(cluster), &preconditions(&secret))
                .await?;
        }
        return Ok(());
    }
    let endpoint = service.endpoint(cluster)?;
    let now = Utc::now();
    if existing
        .as_ref()
        .and_then(|s| current_token(s, &endpoint, now))
        .is_some()
    {
        return Ok(());
    }
    let token = new_token()?;
    let expiry = now + chrono::Duration::seconds(LIFETIME_SECONDS);
    let secret = json!({
        "apiVersion":"v1", "kind":"Secret", "type":"Opaque",
        "metadata":{"name":secret_name(cluster),"namespace":namespace,
                    "labels":{CREDENTIAL_LABEL:"cluster-join",JOIN_ID:join_id(&token)}},
        "stringData":{"token":token,"endpoint":endpoint,
                      "issuedAt":now.to_rfc3339(),"expiresAt":expiry.to_rfc3339()}
    });
    cluster::apply_owned(client, secret, &owner, false).await?;
    Ok(())
}
/// Wake at the token expiry rather than extending its renewal interval by a controller period.
pub async fn next_delay(
    client: Client,
    cluster: &FlameCluster,
    maximum: std::time::Duration,
) -> Result<std::time::Duration, Error> {
    if cluster.spec.kubernetes_endpoint.is_none() {
        return Ok(maximum);
    }
    let secret =
        Api::<Secret>::namespaced(client, &cluster.namespace().expect("namespaced cluster"))
            .get_opt(&secret_name(cluster))
            .await?;
    Ok(secret
        .as_ref()
        .and_then(expires)
        .map(|expiry| {
            expiry
                .signed_duration_since(Utc::now())
                .to_std()
                .unwrap_or(std::time::Duration::from_millis(1))
                .min(maximum)
        })
        .unwrap_or(maximum))
}

fn preconditions(resource: &impl ResourceExt) -> DeleteParams {
    DeleteParams {
        preconditions: Some(Preconditions {
            uid: resource.uid(),
            resource_version: resource.resource_version(),
        }),
        ..Default::default()
    }
}

/// Older releases created proxy RBAC in the operator namespace, outside the
/// cluster's garbage collection scope. Only remove objects owned by this UID.
pub async fn cleanup(
    client: Client,
    cluster: &FlameCluster,
    service: &Service,
) -> Result<(), Error> {
    let owner = Owner::of(cluster)?;
    let name = format!("flame-join-{}", &digest(&owner.uid)?[..20]);
    for (version, kind, namespace) in [
        (
            "rbac.authorization.k8s.io/v1",
            "RoleBinding",
            service.namespace.as_str(),
        ),
        (
            "rbac.authorization.k8s.io/v1",
            "Role",
            service.namespace.as_str(),
        ),
        (
            "v1",
            "ServiceAccount",
            owner.namespace.as_deref().expect("namespaced cluster"),
        ),
    ] {
        let api = cluster::dynamic_api(client.clone(), version, kind, Some(namespace))?;
        if let Some(existing) = api.get_opt(&name).await? {
            cluster::check_owner(&serde_json::to_value(&existing)?, &owner, false)?;
            api.delete(&name, &preconditions(&existing)).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Method, Request, Response};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use std::sync::{Arc, Mutex};

    fn fixture() -> (FlameCluster, Service) {
        let mut cluster = FlameCluster::new(
            "flame-1",
            serde_json::from_value(json!({
                "gateway":{"hostname":"flame.test"}, "kubernetesEndpoint":"https://192.168.1.2:6443"
            }))
            .unwrap(),
        );
        cluster.metadata.namespace = Some("workers".into());
        cluster.metadata.uid = Some("test-uid".into());
        let service = Service {
            namespace: "operator".into(),
            host: None,
            port: 30444,
            cert_hash: "c".repeat(64),
        };
        (cluster, service)
    }

    #[test]
    fn endpoint_uses_node_port_and_cluster_scope() {
        let (mut cluster, mut service) = fixture();
        assert_eq!(
            service.endpoint(&cluster).unwrap(),
            "192.168.1.2:30444/workers/flame-1"
        );
        cluster.spec.kubernetes_endpoint = Some("https://[fd00::3]:6443/".into());
        assert_eq!(
            service.endpoint(&cluster).unwrap(),
            "[fd00::3]:30444/workers/flame-1"
        );
        service.host = Some("flm-mgr".into());
        service.port = 30445;
        assert_eq!(
            service.endpoint(&cluster).unwrap(),
            "flm-mgr:30445/workers/flame-1"
        );
        for invalid in ["host/path", "user@node", "node:80", "a'b", "1.2.3.999", ""] {
            service.host = Some(invalid.into());
            assert!(service.endpoint(&cluster).is_err());
        }
    }

    #[test]
    fn short_token_is_random_scoped_and_expires_at_the_boundary() {
        let now = Utc::now();
        let token = new_token().unwrap();
        assert_ne!(new_token().unwrap(), token);
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 16);
        let mut secret:Secret=serde_json::from_value(json!({"metadata":{"labels":{JOIN_ID:join_id(&token)}},"data":{
            "token":STANDARD.encode(&token), "endpoint":STANDARD.encode("endpoint"),
            "issuedAt":STANDARD.encode(now.to_rfc3339()),"expiresAt":STANDARD.encode((now+chrono::Duration::seconds(900)).to_rfc3339())
        }})).unwrap();
        let after = |seconds| now + chrono::Duration::seconds(seconds);
        assert_eq!(
            current_token(&secret, "endpoint", after(899)),
            Some(token.as_str())
        );
        assert_eq!(current_token(&secret, "endpoint", after(900)), None);
        assert_eq!(current_token(&secret, "endpoint", after(-1)), None);
        assert_eq!(current_token(&secret, "another", now), None);
        secret.labels_mut().remove(JOIN_ID);
        assert_eq!(current_token(&secret, "endpoint", now), None);
    }

    #[tokio::test]
    async fn disabled_enrollment_ignores_unmanaged_secret() {
        let (mut cluster, service) = fixture();
        cluster.spec.kubernetes_endpoint = None;
        let client = Client::new(
            tower::service_fn(|request: Request<Body>| async move {
                assert_eq!(request.method(), Method::GET);
                assert!(request.uri().path().ends_with("/secrets/flame-1-join"));
                let secret =
                    json!({"apiVersion":"v1","kind":"Secret","metadata":{"name":"flame-1-join"}});
                Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                    serde_json::to_vec(&secret).unwrap(),
                )))
            }),
            "default",
        );
        ensure(client, &cluster, &service).await.unwrap();
    }

    #[tokio::test]
    async fn migration_removes_only_owned_proxy_credentials_and_issues_no_bootstrap_jwt() {
        let (cluster, service) = fixture();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let observed = deleted.clone();
        let client = Client::new(
            tower::service_fn(move |request: Request<Body>| {
                let observed = observed.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    let name = path.rsplit('/').next().unwrap();
                    let mut object = json!({"apiVersion":"v1","kind":"Secret","metadata":{
                    "name":name,"uid":"legacy-uid","resourceVersion":"7",
                    "labels":{"flame.xflops.io/owner-uid":"test-uid"}}});
                    match *request.method() {
                        Method::GET if path.ends_with("/secrets/flame-1-join") => {
                            object["data"] = json!({"token":STANDARD.encode("previous-format")});
                        }
                        Method::GET if name.starts_with("flame-join-") => {
                            object["kind"] = json!(if path.contains("/rolebindings/") {
                                "RoleBinding"
                            } else if path.contains("/roles/") {
                                "Role"
                            } else {
                                "ServiceAccount"
                            });
                            if object["kind"] != "ServiceAccount" {
                                object["apiVersion"] = json!("rbac.authorization.k8s.io/v1");
                            }
                        }
                        Method::DELETE => {
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            let params: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(
                                params["preconditions"],
                                json!({"uid":"legacy-uid","resourceVersion":"7"})
                            );
                            observed.lock().unwrap().push(path);
                            object = json!({"apiVersion":"v1","kind":"Status","status":"Success","code":200});
                        }
                        Method::PATCH if path.ends_with("/secrets/flame-1-join") => {
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let data = &spec["stringData"];
                            assert_eq!(data.as_object().unwrap().len(), 4);
                            let token = data["token"].as_str().unwrap();
                            assert!(token_format(token));
                            assert_eq!(spec["metadata"]["labels"][JOIN_ID], join_id(token));
                            assert_eq!(data["endpoint"], "192.168.1.2:30444/workers/flame-1");
                            observed.lock().unwrap().push("issued".into());
                        }
                        _ => panic!("unexpected API request: {path}"),
                    }
                    Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                        serde_json::to_vec(&object).unwrap(),
                    )))
                }
            }),
            "default",
        );
        ensure(client, &cluster, &service).await.unwrap();
        let requests = deleted.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("/namespaces/operator/rolebindings/flame-join-"));
        assert!(requests[1].contains("/namespaces/operator/roles/flame-join-"));
        assert!(requests[2].contains("/namespaces/workers/serviceaccounts/flame-join-"));
        assert_eq!(requests[3], "issued");
    }
}
