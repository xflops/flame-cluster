mod client_policy;

use flame_operator::{
    Error,
    api::{FlameCluster, FlameWorker, OperatorStatus},
};
use flame_operator::{
    bootstrap,
    cluster::{self, Owner},
    enrollment, resources, worker,
};
use futures::StreamExt;
use k8s_openapi::api::{
    apps::v1::Deployment,
    core::v1::{ConfigMap, Secret},
};
use kube::{
    Api, Client, ResourceExt,
    api::{ListParams, Patch, PatchParams, PostParams},
    runtime::{Controller, controller::Action, watcher},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

struct Context {
    client: Client,
    service: bootstrap::Service,
}

const FINALIZER: &str = "flame.xflops.io/gateway-policy";

async fn set_finalizer(cluster: &FlameCluster, client: Client, add: bool) -> Result<(), Error> {
    let mut finalizers = cluster.metadata.finalizers.clone().unwrap_or_default();
    finalizers.retain(|value| value != FINALIZER);
    if add {
        finalizers.push(FINALIZER.into());
    }
    Api::<FlameCluster>::namespaced(client, &cluster.namespace().expect("namespaced CR"))
        .patch(
            &cluster.name_any(),
            &PatchParams::default(),
            &Patch::Merge(json!({"metadata":{
                "resourceVersion":cluster.resource_version(),"finalizers":finalizers
            }})),
        )
        .await?;
    Ok(())
}

async fn write_status(
    cluster: &FlameCluster,
    ctx: &Context,
    status: &OperatorStatus,
) -> Result<(), Error> {
    if cluster.status.as_ref() != Some(status) {
        // Replace the complete status so omitted optional fields and removed map
        // entries disappear. The observed resourceVersion rejects stale writes.
        let mut updated = cluster.clone();
        updated.status = Some(status.clone());
        Api::<FlameCluster>::namespaced(
            ctx.client.clone(),
            &cluster.namespace().expect("namespaced CR"),
        )
        .replace_status(&cluster.name_any(), &PostParams::default(), &updated)
        .await?;
    }
    Ok(())
}

async fn revoke_workers(
    cluster: &FlameCluster,
    ctx: &Context,
    workers: &[FlameWorker],
    all: bool,
) -> Result<(), Error> {
    let mut first_error = None;
    for worker in workers {
        if worker.spec.cluster_ref == cluster.name_any()
            && worker.namespace() == cluster.namespace()
            && (all || worker.spec.disabled || worker.metadata.deletion_timestamp.is_some())
            && let Err(error) = enrollment::revoke(ctx.client.clone(), worker).await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn reconcile(cluster: Arc<FlameCluster>, ctx: Arc<Context>) -> Result<Action, Error> {
    if cluster.metadata.deletion_timestamp.is_some() {
        let workers = Api::<FlameWorker>::namespaced(
            ctx.client.clone(),
            &cluster.namespace().expect("namespaced CR"),
        )
        .list(&ListParams::default())
        .await?;
        revoke_workers(&cluster, &ctx, &workers.items, true).await?;
        if cluster.finalizers().iter().any(|value| value == FINALIZER) {
            cluster::prune_gateway_policies(
                ctx.client.clone(),
                &Owner::of(cluster.as_ref())?,
                None,
            )
            .await?;
            bootstrap::cleanup(ctx.client.clone(), &cluster, &ctx.service).await?;
            set_finalizer(&cluster, ctx.client.clone(), false).await?;
        }
        return Ok(Action::await_change());
    }
    if !cluster.finalizers().iter().any(|value| value == FINALIZER) {
        set_finalizer(&cluster, ctx.client.clone(), true).await?;
        return Ok(Action::requeue(Duration::from_secs(1)));
    }
    match reconcile_inner(&cluster, &ctx).await {
        Ok((status, enrollment_pending)) => {
            let ready = status.conditions[0].status == "True";
            write_status(&cluster, &ctx, &status).await?;
            let maximum = Duration::from_secs(if ready && !enrollment_pending { 30 } else { 10 });
            let delay = bootstrap::next_delay(ctx.client.clone(), &cluster, maximum).await?;
            Ok(Action::requeue(delay))
        }
        Err(error) => {
            let mut status = cluster::status(
                cluster.status.as_ref(),
                cluster.metadata.generation.unwrap_or(0),
                false,
                "ReconcileFailed",
                &error.to_string(),
                BTreeMap::new(),
                BTreeMap::new(),
            );
            status.control_plane_ca = retained_trust(&cluster, &ctx).await;
            let _ = write_status(&cluster, &ctx, &status).await;
            Err(error)
        }
    }
}

async fn public_ca(client: Client, namespace: &str, issuer: &str) -> Result<Option<String>, Error> {
    Api::<ConfigMap>::namespaced(client, namespace)
        .get_opt(issuer)
        .await?
        .and_then(|config| config.data.and_then(|data| data.get("ca.crt").cloned()))
        .map(|pem| flame_operator::tls::public_ca(&pem))
        .transpose()
}

// Flmlet shuts down services when trust is withdrawn. An unrelated failure
// must not revoke previously verified trust, or publish a new CA prematurely.
async fn retained_trust(cluster: &FlameCluster, ctx: &Context) -> Option<String> {
    let previous = cluster.status.as_ref()?;
    let changed = cluster.metadata.generation != Some(previous.observed_generation);
    if changed
        && previous
            .endpoints
            .get("frontend")
            .map_or("", String::as_str)
            != cluster.spec.endpoint
    {
        return None;
    }
    let ca = previous.control_plane_ca.as_ref()?;
    let namespace = cluster.namespace()?;
    match public_ca(
        ctx.client.clone(),
        &namespace,
        &cluster.spec.gateway.issuer_name,
    )
    .await
    {
        Ok(current) if current.as_ref() == Some(ca) => {}
        Err(Error::Kube(_)) if !changed => {} // A failed read is not evidence of removal.
        _ => return None,
    }
    let name = cluster.name_any();
    let tls_name = format!("{name}-control-plane-tls");
    for (version, kind) in [
        ("cert-manager.io/v1", "Certificate"),
        ("gateway.networking.k8s.io/v1", "BackendTLSPolicy"),
    ] {
        let api = cluster::dynamic_api(ctx.client.clone(), version, kind, Some(&namespace)).ok()?;
        let Ok(observed) = api.get_opt(&tls_name).await else {
            if changed {
                return None;
            }
            continue;
        };
        let resource = serde_json::to_value(observed?).ok()?;
        // Across spec generations only carry trust forward when the active
        // certificate and policy still use the selected issuer.
        let issuer = &cluster.spec.gateway.issuer_name;
        let valid = if kind == "Certificate" {
            cluster::condition_ready(&resource, "Ready")
                && (!changed || resource["spec"]["issuerRef"]["name"] == *issuer)
        } else {
            client_policy::backend_accepted(
                &resource,
                &format!("{name}-session-manager"),
                &format!("{name}-gateway"),
                &namespace,
            ) && (!changed
                || resource["spec"]["validation"]["caCertificateRefs"][0]["name"] == *issuer)
        };
        if !valid {
            return None;
        }
    }
    Some(ca.clone())
}

async fn reconcile_inner(
    cluster: &FlameCluster,
    ctx: &Context,
) -> Result<(OperatorStatus, bool), Error> {
    let name = cluster.name_any();
    let namespace = cluster.namespace().expect("namespaced CR");
    let owner = Owner::of(cluster)?;
    // Revocation is a separate first pass: unrelated configuration/issuance failures
    // must never preserve a disabled host's durable Kubernetes identity.
    let host_workers = Api::<FlameWorker>::namespaced(ctx.client.clone(), &namespace)
        .list(&ListParams::default())
        .await?;
    revoke_workers(cluster, ctx, &host_workers.items, false).await?;
    let spec = cluster.spec.clone();
    resources::validate_flame(&name, &spec)?;
    let frontend = resources::frontend_port(&spec)?;
    if [
        frontend,
        frontend + 1,
        spec.gateway.session_port,
        spec.gateway.cache_port,
    ]
    .contains(&ctx.service.port)
    {
        return Err(Error::Invalid(
            "Flame NodePorts overlap the worker enrollment NodePort".into(),
        ));
    }
    bootstrap::ensure(ctx.client.clone(), cluster, &ctx.service).await?;
    for peer in Api::<FlameCluster>::all(ctx.client.clone())
        .list(&ListParams::default())
        .await?
    {
        if peer.uid() != cluster.uid()
            && peer.metadata.deletion_timestamp.is_none()
            && resources::allocations_overlap(&spec, &peer.spec)
        {
            return Err(Error::Invalid(format!(
                "NodePorts overlap with FlameCluster {}/{}; assign distinct ports",
                peer.namespace().unwrap_or_default(),
                peer.name_any()
            )));
        }
    }
    let mut enrollment_pending = false;
    for host in &host_workers.items {
        if host.spec.cluster_ref == name
            && host.namespace() == cluster.namespace()
            && !host.spec.disabled
            && host.metadata.deletion_timestamp.is_none()
            && !enrollment::ensure(ctx.client.clone(), cluster, host).await?
        {
            enrollment_pending = true;
        }
    }
    let cache_endpoints =
        worker::cache_endpoints(cluster, &host_workers.items, chrono::Utc::now())?;
    let cache_endpoints = cache_endpoints.as_slice();
    let policy = resources::gateway_policy(&name, &namespace, &spec, cache_endpoints);
    cluster::apply_gateway_policy(
        ctx.client.clone(),
        policy.clone(),
        &owner,
        spec.adopt_existing,
    )
    .await?;
    cluster::prune_gateway_policies(
        ctx.client.clone(),
        &owner,
        Some((
            policy["metadata"]["namespace"]
                .as_str()
                .expect("policy namespace"),
            policy["metadata"]["name"].as_str().expect("policy name"),
        )),
    )
    .await?;
    let version = &spec.version;
    let image = resources::session_image(&spec);
    let public_ca = public_ca(ctx.client.clone(), &namespace, &spec.gateway.issuer_name).await?;
    let server_secret = Api::<Secret>::namespaced(ctx.client.clone(), &namespace)
        .get_opt(&format!("{name}-control-plane-tls"))
        .await?;
    let certificate_hash =
        flame_operator::tls::certificate_hash(server_secret.as_ref(), public_ca.as_deref())?;
    let mut resources = resources::flame_resources(
        &name,
        &namespace,
        &cluster.uid().expect("cluster UID"),
        &spec,
        &image,
        cache_endpoints,
    )?;
    let server_addresses = flame_operator::tls::server_addresses(cluster, &host_workers.items)?;
    if !server_addresses.is_empty() {
        for resource in &mut resources {
            if resource["kind"] == "Certificate"
                && resource["metadata"]["name"] == format!("{name}-control-plane-tls")
            {
                resource["spec"]["ipAddresses"] = json!(server_addresses);
            }
        }
    }
    if let Some(hash) = certificate_hash {
        for resource in &mut resources {
            if resource["kind"] == "Deployment"
                && resource["metadata"]["name"] == format!("{name}-session-manager")
            {
                resource["spec"]["template"]["metadata"]["annotations"]["flame.xflops.io/control-plane-tls-hash"] =
                    json!(hash);
            }
        }
    }
    let mut applied = BTreeMap::<String, Value>::new();
    for resource in &resources {
        let key = format!(
            "{}/{}",
            resource["kind"].as_str().expect("kind"),
            resource["metadata"]["name"].as_str().expect("name")
        );
        applied.insert(
            key,
            cluster::apply_owned(
                ctx.client.clone(),
                resource.clone(),
                &owner,
                spec.adopt_existing,
            )
            .await?,
        );
    }
    cluster::prune(ctx.client.clone(), &owner, &resources).await?;
    let session = &applied[&format!("Deployment/{name}-session-manager")];
    let gateway = &applied[&format!("Gateway/{name}-gateway")];
    let certificate = &applied[&format!("Certificate/{name}-gateway-tls")];
    let client_certificate = &applied[&format!("Certificate/{name}-admin-client")];
    let mut client_ready = false;
    if cluster::condition_ready(client_certificate, "Ready")
        && let Some(source) = Api::<Secret>::namespaced(ctx.client.clone(), &namespace)
            .get_opt(&format!("{name}-admin-client-tls"))
            .await?
        && let Some(data) = source.data
        && let Some(bundle) = resources::client_secret(&name, &namespace, &spec, &data)?
    {
        cluster::apply_owned(ctx.client.clone(), bundle, &owner, spec.adopt_existing).await?;
        client_ready = true;
    }
    let policies_ready = !spec.gateway.client_auth
        || ["session-https", "cache-grpc"].iter().all(|section| {
            applied
                .get(&format!("ClientTrafficPolicy/{name}-{section}-mtls"))
                .is_some_and(|policy| {
                    client_policy::accepted(policy, &format!("{name}-gateway"), &namespace)
                })
        });
    let server_certificate = &applied[&format!("Certificate/{name}-control-plane-tls")];
    let backend_tls = &applied[&format!("BackendTLSPolicy/{name}-control-plane-tls")];
    let control_plane_tls_ready = public_ca.is_some()
        && cluster::condition_ready(server_certificate, "Ready")
        && client_policy::backend_accepted(
            backend_tls,
            &format!("{name}-session-manager"),
            &format!("{name}-gateway"),
            &namespace,
        );
    let ready = policies_ready
        && control_plane_tls_ready
        && client_ready
        && cluster::deployment_ready(session)
        && cluster::condition_ready(gateway, "Programmed")
        && cluster::condition_ready(certificate, "Ready");
    let g = &spec.gateway;
    let mut status = cluster::status(
        cluster.status.as_ref(),
        cluster.metadata.generation.unwrap_or(0),
        ready,
        if ready {
            "Reconciled"
        } else {
            "WaitingForControlPlane"
        },
        if ready {
            "Session manager, certificate, and Gateway are ready"
        } else {
            "Waiting for Deployment, Certificate, Gateway, and client identity policy readiness"
        },
        BTreeMap::from([
            ("sessionManagerImage".into(), image),
            ("flameRelease".into(), version.clone()),
        ]),
        BTreeMap::from([
            (
                "sessionManager".into(),
                format!("https://{}:{}", g.hostname, g.session_port),
            ),
            (
                "cache".into(),
                format!("grpcs-proxy://{}:{}", g.hostname, g.cache_port),
            ),
        ]),
    );
    if control_plane_tls_ready {
        status.control_plane_ca = public_ca;
    }
    if client_ready {
        status.client_secret = Some(format!("{name}-client"));
    }
    if !spec.endpoint.is_empty() {
        let endpoint = resources::manager_endpoint(&spec.endpoint)?;
        status
            .endpoints
            .insert("frontend".into(), endpoint.to_string());
        status.endpoints.insert(
            "backend".into(),
            format!("{}:{}", endpoint.ip(), endpoint.port() + 1),
        );
    }
    if let Some(ip) = &spec.gateway.ingress_ip {
        status.endpoints.insert("ingressIp".into(), ip.clone());
    }
    Ok((status, enrollment_pending))
}

fn error_policy(object: Arc<FlameCluster>, error: &Error, _: Arc<Context>) -> Action {
    tracing::error!(cluster=%object.name_any(),%error,"reconciliation failed");
    Action::requeue(Duration::from_secs(15))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    flame_operator::init_tracing();
    let client = Client::try_default().await?;
    let (tls, pin) = flame_operator::join::identity()?;
    let service = bootstrap::Service::from_env(pin)?;
    let context = Arc::new(Context {
        client: client.clone(),
        service: service.clone(),
    });
    let controller = Controller::new(
        Api::<FlameCluster>::all(client.clone()),
        watcher::Config::default(),
    );
    let controller = controller
        .owns(
            Api::<Deployment>::all(client.clone()),
            watcher::Config::default(),
        )
        .watches(
            Api::<FlameWorker>::all(client.clone()),
            watcher::Config::default(),
            |worker| {
                worker.namespace().map(|namespace| {
                    kube::runtime::reflector::ObjectRef::<FlameCluster>::new(
                        &worker.spec.cluster_ref,
                    )
                    .within(&namespace)
                })
            },
        )
        .watches(
            Api::<Secret>::all(client.clone()),
            watcher::Config::default(),
            |secret| {
                let name = secret.name_any();
                name.strip_suffix("-admin-client-tls")
                    .or_else(|| name.strip_suffix("-control-plane-tls"))
                    .and_then(|name| {
                        secret.namespace().map(|namespace| {
                            kube::runtime::reflector::ObjectRef::<FlameCluster>::new(name)
                                .within(&namespace)
                        })
                    })
            },
        )
        .shutdown_on_signal()
        .run(reconcile, error_policy, context)
        .for_each(|result| async {
            if let Err(error) = result {
                tracing::error!(%error,"controller error");
            }
        });
    tokio::select! { _=controller=>Ok(()), result=flame_operator::join::serve(client,service,tls)=>result }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use http::{Request, Response};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use std::sync::Mutex;

    #[tokio::test]
    async fn failed_worker_list_only_retains_previously_verified_unchanged_trust() {
        const CA: &str = include_str!("../tests/fixtures/control-plane-ca.pem");
        for case in [
            "healthy",
            "unavailable",
            "missing",
            "invalid",
            "rotated",
            "certificate",
            "policy",
            "unrelated-edit",
            "new-issuer",
            "new-endpoint",
            "edit-unavailable",
        ] {
            let mut cluster = FlameCluster::new(
                "flame",
                serde_json::from_value(json!({"gateway":{"hostname":"flame.test"}})).unwrap(),
            );
            cluster.metadata.namespace = Some("training".into());
            cluster.metadata.uid = Some("cluster-uid".into());
            cluster.metadata.finalizers = Some(vec![FINALIZER.into()]);
            cluster.metadata.generation = Some(match case {
                "unrelated-edit" | "new-issuer" | "new-endpoint" | "edit-unavailable" => 2,
                _ => 1,
            });
            match case {
                "new-issuer" => cluster.spec.gateway.issuer_name = "new-ca".into(),
                "new-endpoint" => cluster.spec.endpoint = "192.168.1.2:30080".into(),
                "unrelated-edit" => cluster.spec.rollout_revision = "restart".into(),
                _ => {}
            }
            cluster.status = Some(OperatorStatus {
                observed_generation: 1,
                control_plane_ca: Some(CA.into()),
                ..Default::default()
            });
            let captured = Arc::new(Mutex::new(None));
            let updated = captured.clone();
            let client = Client::new(
                tower::service_fn(move |request: Request<Body>| {
                    let updated = updated.clone();
                    async move {
                        let path = request.uri().path();
                        let value = if path.ends_with("/status") {
                            let bytes = request.into_body().collect().await.unwrap().to_bytes();
                            let submitted: FlameCluster = serde_json::from_slice(&bytes).unwrap();
                            *updated.lock().unwrap() = submitted.status;
                            return Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                                bytes,
                            )));
                        } else if path.ends_with("/flameworkers")
                            || matches!(case, "unavailable" | "edit-unavailable")
                        {
                            let error = json!({"apiVersion":"v1","kind":"Status","status":"Failure",
                                "reason":"ServiceUnavailable","code":503,"message":"temporary failure"});
                            return Ok(Response::builder()
                                .status(503)
                                .body(Body::from(serde_json::to_vec(&error).unwrap()))
                                .unwrap());
                        } else if path.ends_with("/configmaps/flame-client-ca")
                            || path.ends_with("/configmaps/new-ca")
                        {
                            let data = match case {
                                "missing" => json!({}),
                                "invalid" => json!({"ca.crt":"invalid"}),
                                "rotated" => json!({"ca.crt":format!("{CA}{CA}")}),
                                _ => json!({"ca.crt":CA}),
                            };
                            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{},"data":data})
                        } else if path.ends_with("/certificates/flame-control-plane-tls") {
                            json!({"apiVersion":"cert-manager.io/v1","kind":"Certificate","metadata":{},
                                "spec":{"issuerRef":{"name":"flame-client-ca"}},
                                "status":{"conditions":[{"type":"Ready","status":if case=="certificate" {"False"} else {"True"}}]}})
                        } else {
                            assert!(path.ends_with("/backendtlspolicies/flame-control-plane-tls"));
                            json!({"apiVersion":"gateway.networking.k8s.io/v1","kind":"BackendTLSPolicy","metadata":{"generation":1},
                                "spec":{"targetRefs":[{"group":"","kind":"Service","name":"flame-session-manager","sectionName":"frontend"}],
                                    "validation":{"caCertificateRefs":[{"name":"flame-client-ca"}]}},
                                "status":{"ancestors":[{"controllerName":"gateway.envoyproxy.io/gatewayclass-controller",
                                    "ancestorRef":{"name":"flame-gateway"},"conditions":[
                                        {"type":"Accepted","status":"True","observedGeneration":1},
                                        {"type":"ResolvedRefs","status":if case=="policy" {"False"} else {"True"},"observedGeneration":1}]}]}})
                        };
                        Ok(Response::new(Body::from(
                            serde_json::to_vec(&value).unwrap(),
                        )))
                    }
                }),
                "default",
            );
            let context = Context {
                client,
                service: bootstrap::Service {
                    namespace: "operator".into(),
                    host: None,
                    port: 30444,
                    cert_hash: "a".repeat(64),
                },
            };
            assert!(
                reconcile(Arc::new(cluster), Arc::new(context))
                    .await
                    .is_err()
            );
            let status = captured.lock().unwrap().take().unwrap();
            assert_eq!(status.conditions[0].reason, "ReconcileFailed");
            assert_eq!(
                status.control_plane_ca.as_deref(),
                matches!(case, "healthy" | "unavailable" | "unrelated-edit").then_some(CA),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn readiness_loss_removes_stale_trust_credentials_and_endpoints() {
        for reason in ["WaitingForControlPlane", "ReconcileFailed"] {
            let mut cluster = FlameCluster::new(
                "flame",
                serde_json::from_value(json!({"gateway":{"hostname":"flame.test"}})).unwrap(),
            );
            cluster.metadata.namespace = Some("flame-system".into());
            cluster.metadata.resource_version = Some("7".into());
            let mut ready = cluster::status(
                None,
                1,
                true,
                "Reconciled",
                "ready",
                BTreeMap::from([("flameRelease".into(), "old".into())]),
                BTreeMap::from([("frontend".into(), "192.168.1.2:30080".into())]),
            );
            ready.control_plane_ca = Some("old trust".into());
            ready.client_secret = Some("flame-client".into());
            cluster.status = Some(ready);
            let desired = cluster::status(
                cluster.status.as_ref(),
                2,
                false,
                reason,
                "waiting",
                BTreeMap::new(),
                BTreeMap::new(),
            );
            let persisted = Arc::new(Mutex::new(cluster.clone()));
            let captured = persisted.clone();
            let client = Client::new(
                tower::service_fn(move |request: Request<Body>| {
                    let captured = captured.clone();
                    async move {
                        // A PUT to /status replaces fields; the previous merge PATCH
                        // left omitted trust fields and old endpoint keys in place.
                        assert_eq!(request.method(), http::Method::PUT);
                        assert_eq!(
                            request.uri().path(),
                            "/apis/flame.xflops.io/v1alpha1/namespaces/flame-system/flameclusters/flame/status"
                        );
                        let bytes = request.into_body().collect().await.unwrap().to_bytes();
                        let updated: FlameCluster = serde_json::from_slice(&bytes).unwrap();
                        let response = {
                            let mut existing = captured.lock().unwrap();
                            assert_eq!(updated.resource_version(), existing.resource_version());
                            existing.status = updated.status;
                            serde_json::to_vec(&*existing).unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(Response::new(Body::from(response)))
                    }
                }),
                "default",
            );
            let ctx = Context {
                client,
                service: bootstrap::Service {
                    namespace: "operator".into(),
                    host: None,
                    port: 30444,
                    cert_hash: "a".repeat(64),
                },
            };
            write_status(&cluster, &ctx, &desired).await.unwrap();
            let observed = persisted.lock().unwrap().clone();
            assert_eq!(observed.status.as_ref(), Some(&desired));
            let status = observed.status.as_ref().unwrap();
            assert!(status.control_plane_ca.is_none());
            assert!(status.client_secret.is_none());
            assert!(status.endpoints.is_empty());
            assert!(status.resolved_versions.is_empty());
        }
    }

    #[tokio::test]
    async fn stale_status_update_returns_conflict_instead_of_overwriting_newer_state() {
        let mut cluster = FlameCluster::new(
            "flame",
            serde_json::from_value(json!({"gateway":{"hostname":"flame.test"}})).unwrap(),
        );
        cluster.metadata.namespace = Some("flame-system".into());
        cluster.metadata.resource_version = Some("7".into());
        let client = Client::new(
            tower::service_fn(|request: Request<Body>| async move {
                assert_eq!(request.method(), http::Method::PUT);
                let bytes = request.into_body().collect().await.unwrap().to_bytes();
                let submitted: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(submitted["metadata"]["resourceVersion"], "7");
                Ok::<_, std::convert::Infallible>(Response::builder().status(409).body(Body::from(
                serde_json::to_vec(&json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"Conflict","code":409,"message":"resourceVersion is stale"})).unwrap()
            )).unwrap())
            }),
            "default",
        );
        let ctx = Context {
            client,
            service: bootstrap::Service {
                namespace: "operator".into(),
                host: None,
                port: 30444,
                cert_hash: "a".repeat(64),
            },
        };
        let desired = cluster::status(
            None,
            1,
            false,
            "WaitingForControlPlane",
            "waiting",
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert!(
            matches!(write_status(&cluster, &ctx, &desired).await, Err(Error::Kube(kube::Error::Api(error))) if error.code == 409)
        );
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use http::{Request, Response};
    use kube::client::Body;
    use std::sync::Mutex;

    #[tokio::test]
    async fn disabled_and_deleting_credentials_are_revoked_before_unrelated_reconciliation_failures()
     {
        for failure in [
            "gateway",
            "bootstrap",
            "port-conflict",
            "worker-cache",
            "foreign-worker",
            "cluster-delete",
        ] {
            let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
            let captured = deleted.clone();
            let client = Client::new(
                tower::service_fn(move |request: Request<Body>| {
                    let captured = captured.clone();
                    async move {
                        let path = request.uri().path();
                        let value = if request.method() == http::Method::DELETE {
                            captured.lock().unwrap().push(path.to_owned());
                            json!({"apiVersion":"v1","kind":"Status","status":"Success","code":200})
                        } else if path.ends_with("/flameworkers") {
                            let disabled = json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","metadata":{"name":"disabled","namespace":"flame-system","uid":"disabled-uid"},"spec":{"clusterRef":"flame","address":"192.168.1.8","disabled":true}});
                            let deleting = json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","metadata":{"name":"deleting","namespace":"flame-system","uid":"deleting-uid","deletionTimestamp":"2026-11-20T01:00:00Z"},"spec":{"clusterRef":"flame","address":"192.168.1.9"}});
                            let active = json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","metadata":{"name":"active","namespace":"flame-system","uid":"active-uid"},"spec":{"clusterRef":"flame","address":if failure=="worker-cache" {"0.0.0.0"} else {"192.168.1.10"}}});
                            json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorkerList","metadata":{},"items":[disabled,deleting,active]})
                        } else if path.ends_with("/networkpolicies") {
                            assert_eq!(failure, "cluster-delete");
                            return Ok::<_,std::convert::Infallible>(Response::builder().status(500).body(Body::from(serde_json::to_vec(&json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"InternalError","code":500,"message":"cleanup unavailable"})).unwrap())).unwrap());
                        } else if path.ends_with("/flameclusters") {
                            json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameClusterList","metadata":{},"items":if failure=="port-conflict" {vec![json!({"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameCluster","metadata":{"name":"peer","namespace":"other","uid":"peer-uid"},"spec":{"gateway":{"hostname":"peer.test"}}})]}else{vec![]}})
                        } else if path.ends_with("/secrets/flame-join") {
                            if failure != "bootstrap" {
                                return Ok(Response::builder().status(404).body(Body::from(serde_json::to_vec(&json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"NotFound","code":404,"message":"not found"})).unwrap())).unwrap());
                            }
                            return Ok::<_,std::convert::Infallible>(Response::builder().status(500).body(Body::from(serde_json::to_vec(&json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"InternalError","code":500,"message":"bootstrap unavailable"})).unwrap())).unwrap());
                        } else {
                            let (name, uid) = if path.contains("flmlet-disabled-") {
                                (
                                    "disabled",
                                    if failure == "foreign-worker" {
                                        "foreign-uid"
                                    } else {
                                        "disabled-uid"
                                    },
                                )
                            } else if path.contains("flmlet-active-") {
                                assert_eq!(failure, "cluster-delete");
                                ("active", "active-uid")
                            } else {
                                assert!(
                                    path.contains("flmlet-deleting-"),
                                    "unexpected request {path}"
                                );
                                ("deleting", "deleting-uid")
                            };
                            let kind = if path.contains("/serviceaccounts/") {
                                "ServiceAccount"
                            } else if path.contains("/rolebindings/") {
                                "RoleBinding"
                            } else if path.contains("/roles/") {
                                "Role"
                            } else {
                                "Secret"
                            };
                            json!({"apiVersion":if kind.starts_with("Role") {"rbac.authorization.k8s.io/v1"}else{"v1"},"kind":kind,"metadata":{"name":path.rsplit('/').next().unwrap(),"namespace":"flame-system","uid":"credential-uid","resourceVersion":"7","ownerReferences":[{"apiVersion":"flame.xflops.io/v1alpha1","kind":"FlameWorker","name":name,"uid":uid,"controller":true}]}})
                        };
                        Ok(Response::new(Body::from(
                            serde_json::to_vec(&value).unwrap(),
                        )))
                    }
                }),
                "default",
            );
            let mut cluster=FlameCluster::new("flame",serde_json::from_value(json!({"gateway":{"hostname":if failure=="gateway" {"https://invalid.test"}else{"flame.test"}}})).unwrap());
            cluster.metadata.namespace = Some("flame-system".into());
            cluster.metadata.uid = Some("cluster-uid".into());
            if failure == "bootstrap" {
                cluster.spec.kubernetes_endpoint = Some("https://api.example.test:6443".into());
            }
            let context = Context {
                client,
                service: bootstrap::Service {
                    namespace: "operator".into(),
                    host: None,
                    port: 30444,
                    cert_hash: "a".repeat(64),
                },
            };
            let failed = if failure == "cluster-delete" {
                cluster.metadata.deletion_timestamp =
                    Some(serde_json::from_value(json!("2026-11-20T01:00:00Z")).unwrap());
                cluster.metadata.finalizers = Some(vec![FINALIZER.into()]);
                reconcile(Arc::new(cluster), Arc::new(context))
                    .await
                    .is_err()
            } else {
                reconcile_inner(&cluster, &context).await.is_err()
            };
            assert!(failed, "expected {failure} to fail after revocation");
            let deleted = deleted.lock().unwrap();
            assert_eq!(
                deleted.len(),
                if failure == "foreign-worker" {
                    4
                } else if failure == "cluster-delete" {
                    12
                } else {
                    8
                },
                "revocation blocked by {failure}: {deleted:?}"
            );
            assert!(
                deleted
                    .iter()
                    .filter(|path| path.contains("flmlet-deleting-"))
                    .count()
                    == 4
            );
        }
    }
}
