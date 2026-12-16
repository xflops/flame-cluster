//! HTTPS worker enrollment, with automatic certificate verification using the short token.
use crate::{
    Error,
    api::{FlameCluster, FlameWorker, FlameWorkerSpec},
    bootstrap, digest, enrollment,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Api, Client, ResourceExt,
    api::{ListParams, PostParams},
};
use ring::hmac;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fmt::Write, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio_rustls::TlsAcceptor;
const KEY_ANNOTATION: &str = "flame.xflops.io/enrollment-key-sha256";
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    namespace: String,
    cluster: String,
    worker: String,
    address: String,
    enrollment_key: String,
    token: String,
    max_executors: Option<u32>,
    manage_object_cache: Option<bool>,
    shims: Option<Vec<String>>,
}
struct Failure(StatusCode, &'static str);
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        tracing::error!(%error,"worker enrollment failed");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "enrollment is temporarily unavailable",
        )
    }
}
impl From<kube::Error> for Failure {
    fn from(error: kube::Error) -> Self {
        Self::from(Error::Kube(error))
    }
}
fn dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
}
fn dns(value: &str, max: usize) -> bool {
    if max > 63 {
        return value.len() <= max && value.split('.').all(dns_label);
    }
    value.len() <= max && dns_label(value)
}
fn claim(worker: &FlameWorker, cluster: &FlameCluster, key_hash: &str) -> bool {
    !worker.spec.disabled
        && worker.metadata.deletion_timestamp.is_none()
        && worker.spec.cluster_ref == cluster.name_any()
        && worker
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(KEY_ANNOTATION))
            .is_some_and(|stored| stored == key_hash)
        && worker
            .metadata
            .owner_references
            .as_ref()
            .is_some_and(|owners| {
                owners.iter().any(|owner| {
                    Some(&owner.uid) == cluster.metadata.uid.as_ref()
                        && owner.controller == Some(true)
                })
            })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    id: String,
}

struct Enrollment {
    cluster: FlameCluster,
    endpoint: String,
    token: String,
}

const DENIED: Failure = Failure(
    StatusCode::FORBIDDEN,
    "invalid or expired cluster join token",
);

// Both routes check the current Secret and its owner. A proof by itself never
// authorizes a worker, and rotation takes effect between requests.
async fn enrollment_for(
    client: &Client,
    service: &bootstrap::Service,
    namespace: &str,
    name: &str,
) -> Result<Enrollment, Failure> {
    if !dns(namespace, 63) || !dns(name, 32) {
        return Err(Failure(StatusCode::BAD_REQUEST, "invalid enrollment scope"));
    }
    let clusters = Api::<FlameCluster>::namespaced(client.clone(), namespace);
    let cluster = clusters
        .get_opt(name)
        .await?
        .filter(|cluster| cluster.metadata.deletion_timestamp.is_none())
        .ok_or(DENIED)?;
    if cluster.spec.kubernetes_endpoint.is_none() {
        return Err(Failure(
            StatusCode::FORBIDDEN,
            "cluster enrollment is not enabled",
        ));
    }
    let secret = Api::<Secret>::namespaced(client.clone(), namespace)
        .get_opt(&bootstrap::secret_name(&cluster))
        .await?
        .ok_or(DENIED)?;
    crate::cluster::check_owner(
        &serde_json::to_value(&secret).map_err(Error::from)?,
        &crate::cluster::Owner::of(&cluster)?,
        false,
    )?;
    let endpoint = service.endpoint(&cluster)?;
    let token = bootstrap::current_token(&secret, &endpoint, chrono::Utc::now()).ok_or(DENIED)?;
    Ok(Enrollment {
        cluster,
        endpoint,
        token: token.to_owned(),
    })
}

// The worker sees the certificate on its TLS socket. Signing the operator's
// own certificate hash prevents forwarding this proof to a different TLS peer.
async fn proof(
    State((client, service)): State<(Client, bootstrap::Service)>,
    Json(lookup): Json<Lookup>,
) -> Result<Response, Failure> {
    if lookup.id.len() != 32
        || !lookup
            .id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(DENIED);
    }
    // Select only metadata. A stale, ambiguous or forged label must never
    // direct a worker to another Flame or authorize enrollment.
    let selector = ListParams::default()
        .labels(&format!("{}={}", bootstrap::JOIN_ID, lookup.id))
        .limit(2);
    let matches = Api::<Secret>::all(client.clone())
        .list_metadata(&selector)
        .await?;
    let [secret] = matches.items.as_slice() else {
        return Err(DENIED);
    };
    if matches.metadata.continue_.is_some_and(|s| !s.is_empty()) {
        return Err(DENIED);
    }
    let namespace = secret.metadata.namespace.as_deref().ok_or(DENIED)?;
    let cluster = secret
        .metadata
        .name
        .as_deref()
        .and_then(|name| name.strip_suffix("-join"))
        .ok_or(DENIED)?;
    let enrollment = enrollment_for(&client, &service, namespace, cluster).await?;
    if bootstrap::join_id(&enrollment.token) != lookup.id {
        return Err(DENIED);
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, enrollment.token.as_bytes());
    let message = format!(
        "flame-join-v1\n{}\n{}",
        enrollment.endpoint, service.cert_hash
    );
    let tag = hmac::sign(&key, message.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in tag.as_ref() {
        write!(hex, "{byte:02x}").expect("writing to String");
    }
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({"namespace":namespace,"cluster":cluster,"proof":hex})),
    )
        .into_response())
}

async fn enroll(
    State((client, service)): State<(Client, bootstrap::Service)>,
    Json(request): Json<Request>,
) -> Result<Response, Failure> {
    if !dns(&request.worker, 253)
        || request.enrollment_key.len() < 32
        || request.enrollment_key.len() > 256
    {
        return Err(Failure(
            StatusCode::BAD_REQUEST,
            "invalid enrollment request",
        ));
    }
    if !bootstrap::token_format(&request.token) {
        return Err(DENIED);
    }
    let Enrollment { cluster, token, .. } =
        enrollment_for(&client, &service, &request.namespace, &request.cluster).await?;
    if !bool::from(token.as_bytes().ct_eq(request.token.as_bytes())) {
        return Err(DENIED);
    }
    let key_hash = digest(&request.enrollment_key)?;
    let workers = Api::<FlameWorker>::namespaced(client.clone(), &request.namespace);
    let worker = if let Some(worker) = workers.get_opt(&request.worker).await? {
        worker
    } else {
        let spec: FlameWorkerSpec = serde_json::from_value(json!({
            "clusterRef": request.cluster,
            "address": request.address,
            "maxExecutors": request.max_executors.unwrap_or(10),
            "manageObjectCache": request.manage_object_cache.unwrap_or(false),
            "shims": request.shims.unwrap_or_else(flame_api::default_shims)
        }))
        .map_err(Error::from)?;
        flame_api::validation::worker_spec(&spec)
            .and_then(|()| flame_api::validation::worker_endpoint(&spec, &cluster.spec).map(|_| ()))
            .map_err(|_| {
                Failure(
                    StatusCode::BAD_REQUEST,
                    "invalid worker configuration or FlameCluster endpoint",
                )
            })?;
        let mut worker = FlameWorker::new(&request.worker, spec);
        worker.metadata.namespace = Some(request.namespace.clone());
        worker.metadata.annotations = Some([(KEY_ANNOTATION.into(), key_hash.clone())].into());
        worker.metadata.owner_references = Some(vec![
            k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                api_version: "flame.xflops.io/v1alpha1".into(),
                kind: "FlameCluster".into(),
                name: cluster.name_any(),
                uid: cluster
                    .uid()
                    .ok_or_else(|| Error::Invalid("cluster UID is missing".into()))?,
                controller: Some(true),
                block_owner_deletion: Some(true),
            },
        ]);
        match workers.create(&PostParams::default(), &worker).await {
            Ok(worker) => worker,
            Err(kube::Error::Api(error)) if error.code == 409 => {
                workers.get(&request.worker).await?
            }
            Err(error) => return Err(error.into()),
        }
    };
    if !claim(&worker, &cluster, &key_hash) {
        return Err(Failure(
            StatusCode::CONFLICT,
            "worker is disabled or belongs to another enrollment",
        ));
    }
    match enrollment::worker_kubeconfig(client,&cluster,&worker).await? {
        Some(kubeconfig)=>Ok((StatusCode::OK,Json(json!({"namespace":request.namespace,"worker":request.worker,"kubeconfig":kubeconfig}))).into_response()),
        None=>Ok((StatusCode::ACCEPTED,Json(json!({"namespace":request.namespace,"worker":request.worker,"status":"pending"}))).into_response()),
    }
}
/// The private key never leaves this process. After a restart, a fresh proof
/// authenticates the new certificate with the same unexpired token.
pub fn identity() -> Result<(TlsAcceptor, String), Error> {
    let key = rcgen::generate_simple_self_signed(vec!["flame-operator".into()])
        .map_err(|e| Error::Invalid(format!("generating enrollment certificate: {e}")))?;
    let cert = key.cert.der().clone();
    let pin = format!("{:x}", Sha256::digest(cert.as_ref()));
    let private = rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], private.into())
        .map_err(|e| Error::Invalid(format!("configuring enrollment TLS: {e}")))?;
    Ok((TlsAcceptor::from(Arc::new(config)), pin))
}

pub async fn serve(
    client: Client,
    service: bootstrap::Service,
    tls: TlsAcceptor,
) -> Result<(), Error> {
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(|| async { "ok" }))
        .route("/join/proof", post(proof))
        .route("/join", post(enroll))
        .layer(DefaultBodyLimit::max(8192))
        .with_state((client, service));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8081").await?;
    // Bound concurrent connections and include handshake and body reads in
    // the deadline. An idle peer must not block the next worker or probe.
    let limit = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(error) => {
                // A transient accept error must not restart the controller and rotate every pin.
                tracing::warn!(%error, "could not accept enrollment connection");
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let tls = tls.clone();
        let http = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(Duration::from_secs(30), async {
                let Ok(stream) = tls.accept(socket).await else {
                    return;
                };
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(stream), http)
                    .await;
            })
            .await;
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    #[test]
    fn restart_generates_a_new_certificate_pin() {
        let (_, pin) = identity().unwrap();
        assert_eq!(pin.len(), 64);
        assert_ne!(pin, identity().unwrap().1);
    }

    #[test]
    fn existing_worker_requires_bound_key_and_cluster_owner() {
        let mut cluster = FlameCluster::new(
            "flame",
            serde_json::from_value(json!({"gateway":{"hostname":"test.local"}})).unwrap(),
        );
        cluster.metadata.uid = Some("cluster-uid".into());
        let mut worker = FlameWorker::new(
            "host",
            serde_json::from_value(json!({"clusterRef":"flame","address":"192.168.1.8"})).unwrap(),
        );
        worker.metadata.annotations = Some([(KEY_ANNOTATION.into(), "correct".into())].into());
        assert!(!claim(&worker, &cluster, "correct"));
        worker.metadata.owner_references=Some(vec![serde_json::from_value(json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameCluster","name":"flame","uid":"cluster-uid","controller":true})).unwrap()]);
        assert!(claim(&worker, &cluster, "correct"));
        assert!(!claim(&worker, &cluster, "incorrect"));
        worker.spec.disabled = true;
        assert!(!claim(&worker, &cluster, "correct"));
    }
    #[tokio::test]
    async fn discovery_denies_invalid_missing_and_ambiguous_ids_without_reading_secret_data() {
        use kube::client::Body;
        let item = json!({"metadata":{"name":"flame-join","namespace":"team-a"}});
        for (id, items, more) in [
            ("x,y".into(), json!([]), false),
            ("0".repeat(32), json!([]), false),
            ("1".repeat(32), json!([item, item]), false),
            ("2".repeat(32), json!([item]), true),
        ] {
            let invalid = id == "x,y";
            let client = Client::new(
                tower::service_fn(move |request: http::Request<Body>| {
                    assert!(!invalid, "invalid ID must not reach Kubernetes");
                    assert_eq!(request.uri().path(), "/api/v1/secrets");
                    let mut list = json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","metadata":{},"items":items});
                    if more {
                        list["metadata"]["continue"] = json!("next-page");
                    }
                    async move {
                        Ok::<_, std::convert::Infallible>(http::Response::new(Body::from(
                            serde_json::to_vec(&list).unwrap(),
                        )))
                    }
                }),
                "default",
            );
            let service = bootstrap::Service {
                namespace: "operator".into(),
                host: None,
                port: 30444,
                cert_hash: "d".repeat(64),
            };
            let result = proof(State((client, service)), Json(Lookup { id })).await;
            assert!(matches!(result, Err(Failure(StatusCode::FORBIDDEN, _))));
        }
    }

    #[tokio::test]
    async fn handler_rejects_old_expired_and_foreign_claims_before_issuing_credentials() {
        use http_body_util::BodyExt;
        use kube::client::Body;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for case in [
            "old",
            "expired",
            "foreign",
            "pending",
            "disabled-enrollment",
            "pending-host",
            "pending-cri",
            "invalid-shim",
            "rejoin-host",
        ] {
            let creates = Arc::new(AtomicUsize::new(0));
            let counted = creates.clone();
            let service = bootstrap::Service {
                namespace: "operator".into(),
                host: None,
                port: 30444,
                cert_hash: "d".repeat(64),
            };
            let token = "A".repeat(22);
            // Simulate rotation between metadata discovery and reading the Secret.
            let current = if case == "old" {
                "B".repeat(22)
            } else {
                token.clone()
            };
            let client = Client::new(
                tower::service_fn(move |request: http::Request<Body>| {
                    let counted = counted.clone();
                    let current = current.clone();
                    async move {
                        let method = request.method().clone();
                        let path = request.uri().path().to_owned();
                        let mut value = if method == http::Method::POST
                            && path.ends_with("/flameworkers")
                        {
                            counted.fetch_add(1, Ordering::SeqCst);
                            let bytes = request.into_body().collect().await.unwrap().to_bytes();
                            let mut value: serde_json::Value =
                                serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(
                                value["spec"]["shims"],
                                json!(if case == "pending-host" {
                                    vec!["host"]
                                } else if case == "pending-cri" {
                                    vec!["cri"]
                                } else {
                                    vec!["cri", "host"]
                                })
                            );
                            value["metadata"]["uid"] = json!("new-worker");
                            value
                        } else if method == http::Method::PATCH {
                            assert!(
                                !path.contains("/flameworkers/"),
                                "rejoin must preserve existing Worker spec"
                            );
                            let bytes = request.into_body().collect().await.unwrap().to_bytes();
                            serde_json::from_slice(&bytes).unwrap()
                        } else if path == "/api/v1/secrets" {
                            let query = request.uri().query().unwrap();
                            assert!(query.contains("8a5bdb4cc15164126c6ef2668de9dd24"));
                            assert!(query.contains("limit=2"));
                            assert!(
                                request.headers()["accept"]
                                    .to_str()
                                    .unwrap()
                                    .contains("PartialObjectMetadataList")
                            );
                            json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadataList","metadata":{},
                                "items":[{"metadata":{"namespace":"team-a","name":"flame-join"}}]})
                        } else if path.ends_with("/flameclusters/flame") {
                            let mut cluster = json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameCluster","metadata":{"name":"flame","namespace":"team-a","uid":"cluster-uid"},"spec":{"gateway":{"hostname":"flame.test"},"endpoint":"192.168.1.2:30080","kubernetesEndpoint":"https://api.example.test:6443"}});
                            if case == "disabled-enrollment" {
                                cluster["spec"]
                                    .as_object_mut()
                                    .unwrap()
                                    .remove("kubernetesEndpoint");
                            }
                            cluster
                        } else if path.ends_with("/secrets/flame-join") {
                            let expiry = chrono::Utc::now()
                                + chrono::Duration::seconds(if case == "expired" {
                                    -1
                                } else {
                                    900
                                });
                            json!({"apiVersion":"v1","kind":"Secret","metadata":{"name":"flame-join","namespace":"team-a","labels":{"flame.xflops.io/owner-uid":"cluster-uid",bootstrap::JOIN_ID:bootstrap::join_id(&current)}},"data":{"token":STANDARD.encode(current),"issuedAt":STANDARD.encode(chrono::Utc::now().to_rfc3339()),"endpoint":STANDARD.encode("api.example.test:30444/team-a/flame"),"expiresAt":STANDARD.encode(expiry.to_rfc3339())}})
                        } else if case == "rejoin-host" && path.ends_with("/flameworkers/host") {
                            json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","metadata":{"name":"host","namespace":"team-a","uid":"existing","annotations":{KEY_ANNOTATION:digest(&"a".repeat(64)).unwrap()},"ownerReferences":[{"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameCluster","name":"flame","uid":"cluster-uid","controller":true}]},"spec":{"clusterRef":"flame","address":"192.168.1.8","shims":["host"]}})
                        } else if case == "foreign" && path.ends_with("/flameworkers/host") {
                            json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","metadata":{"name":"host","namespace":"team-a","uid":"existing"},"spec":{"clusterRef":"flame","address":"192.168.1.8"}})
                        } else {
                            return Ok::<_,std::convert::Infallible>(http::Response::builder().status(404).body(Body::from(serde_json::to_vec(&json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"NotFound","code":404,"message":"not found"})).unwrap())).unwrap());
                        };
                        if value["kind"] == "Secret" {
                            value["type"] = json!("Opaque");
                        }
                        Ok(http::Response::new(Body::from(
                            serde_json::to_vec(&value).unwrap(),
                        )))
                    }
                }),
                "default",
            );
            let result = proof(
                State((client.clone(), service.clone())),
                Json(Lookup {
                    id: "8a5bdb4cc15164126c6ef2668de9dd24".into(),
                }),
            )
            .await;
            if matches!(case, "disabled-enrollment" | "expired" | "old") {
                assert!(matches!(result, Err(Failure(StatusCode::FORBIDDEN, _))));
            } else {
                // Known answer computed independently with Python hmac.digest.
                let response = result.unwrap_or_else(IntoResponse::into_response);
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()["cache-control"], "no-store");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    json!({"namespace":"team-a","cluster":"flame","proof":"fc9e6fceb51abae8cdc95734fddb7c6769afefb4064541bda2d86304f253e9b5"})
                );
            }
            assert_eq!(creates.load(Ordering::SeqCst), 0);
            let request = Request {
                namespace: "team-a".into(),
                cluster: "flame".into(),
                worker: "host".into(),
                address: "192.168.1.8".into(),
                enrollment_key: "a".repeat(64),
                token,
                max_executors: Some(2),
                manage_object_cache: Some(true),
                shims: match case {
                    "pending-host" => Some(vec!["host".into()]),
                    "pending-cri" => Some(vec!["cri".into()]),
                    "invalid-shim" => Some(vec!["unknown".into()]),
                    "rejoin-host" => Some(vec!["cri".into()]),
                    _ => None,
                },
            };
            let response = match enroll(State((client, service)), Json(request)).await {
                Ok(response) => response,
                Err(error) => error.into_response(),
            };
            assert_eq!(
                response.status(),
                match case {
                    "foreign" => StatusCode::CONFLICT,
                    "pending" | "pending-host" | "pending-cri" | "rejoin-host" =>
                        StatusCode::ACCEPTED,
                    "invalid-shim" => StatusCode::BAD_REQUEST,
                    _ => StatusCode::FORBIDDEN,
                },
                "case {case}"
            );
            assert_eq!(
                creates.load(Ordering::SeqCst),
                usize::from(matches!(case, "pending" | "pending-host" | "pending-cri"))
            );
        }
    }
}
