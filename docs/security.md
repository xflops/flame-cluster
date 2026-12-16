# Security boundaries

## Worker transport

Envoy session/cache NodePorts `30443`/`31443` use TLS and require the configured
cluster client identity when `gateway.clientAuth` is enabled (the default).
The session-manager ports `30080`/`30081` use native server-authenticated TLS.
Reaching them still bypasses gateway client-certificate authentication: native
Flame mTLS is future work. Their NodePorts are available on every node,
including addresses other than the advertised private `spec.endpoint`.

CNI/VNI isolation is deferred. Until it is enforced, this deployment assumes
trusted worker and Kubernetes networks. TLS encrypts these connections but does
not authorize their callers. SREs must prevent untrusted clients and
workloads from reaching the raw session-manager ports, cache endpoints and
internal management Services. Advertising a private IP does not enforce this
boundary. This release does not provide tenant network isolation.

Both FLM listeners verify as the selected service DNS name or declared worker
endpoint IP. Envoy also verifies its TLS upstream through BackendTLSPolicy.
Only certificate-only public CA trust is distributed through cluster status;
the FLM server private key stays in its Kubernetes Secret. Missing or invalid
worker trust fails closed. The optional worker object cache remains a private
`grpc://` endpoint in this change.

## Workload runtimes

New workers enable both CRI and Host shims by default (`cri,host`), including
Host execution as root. The SRE supplies and secures the CRI runtime and its
network configuration; setup does not install the CRI runtime. Flmlet installs
FEM through the trusted upstream Flame installer, including its systemd units,
then writes configuration and restarts its services. Append `--shims cri`,
`--shims host` or `--shims cri,host` to the join command. You can also
configure `FlameWorker.spec.shims` directly.

flmlet manages host services as root. Host-shim tasks inherit the FEM service
identity, currently root, so Host mode requires workload authors to be trusted
host administrators. Such tasks can read local worker credentials, change host
services and bypass subsequent revocation. File permissions do not isolate
credentials from root workloads. CRI isolation depends on runtime and application
configuration; allowing privileged containers or host credential mounts defeats
that isolation.

## Console access

The console/UI Services default to ClusterIP. The console provides administrative
FLM reads and session mutations; it does not authenticate users or implement
tenant authorization. Expose it only through trusted access or an SRE-managed
authentication proxy. Backend mTLS authenticates the console to FLM, not users
to the console.

`CONSOLE_ALLOWED_HOSTS` and Helm `cluster.security.allowedHosts` restrict API Host headers
to explicit hostnames or IPs. Loopback names are allowed by default for local
port forwarding. Add the actual console hostname when configuring an ingress.
This protects against DNS rebinding; it is not user authentication. Session/task
metadata can include application-provided messages, commands and URLs and should
be treated as administrative data.

## Namespace boundaries

Each managed Flame uses its own namespace for its FlameCluster, FlameWorkers,
certificates, client bundle, and join Secret. Worker Roles reference only the
named worker/FlameCluster in that namespace. Cross-namespace worker reads and
client Secret reads are forbidden. Gateway client URI SANs bind namespace, Flame
name, and UID, preventing a client identity from authenticating to another Flame.

The central management ServiceAccount receives `get`/`list` on FlameWorkers in
each configured namespace, and `get` on that namespace's exact join and
client-bundle Secrets. It cannot write workers or list them cluster-wide. The
Nodes endpoint filters workers to the selected Flame's `spec.clusterRef` and
does not fall back to FLM registration inventory. Settings intentionally exposes
the selected `flame.yaml` bundle, including its TLS client private key, to trusted
administrators. It cannot list or write Secrets, read unrelated Secrets, or
retrieve FLM server private keys. Downloads return only the bundle entry, with
attachment and `no-store` headers; Secret names and contents are not included in
public connection metadata. Connection metadata is an explicit ordered catalog,
and the UI shows namespace labels; switching namespaces changes the FLM client,
join source, and download source together. Administrative UI/API access still
spans all configured Flames; namespace scoping is not an end-user login/authorization system.

These resource and credential boundaries do not change the native worker-port
network boundary described above. SREs must still restrict raw NodePort and
worker-cache traffic appropriately.

## Enrollment credentials

The `flame.yaml` client bundle embeds a TLS client certificate and private key.
The operator requests a one-year (`8760h`) client certificate and renewal thirty
days (`720h`) before expiry. The SRE-managed issuer must permit that lifetime.
Mounted bundles follow certificate rotation; copies exported to a host must be
refreshed separately before their embedded certificate expires. The FLM server
certificate lasts 30 days (`720h`) and renews eight hours before expiry.

The operator generates a random 128-bit join token for each Flame every
15 minutes. Anyone with the current token can enroll new workers in that
Flame until it rotates or expires. Restrict the operator's HTTPS NodePort
(`30444` by default) to trusted worker networks. Obtain the entire command
over a trusted channel. Anyone with the current token can also produce the
operator's enrollment proof.

The installer sends only a token ID to HTTPS `POST /join/proof`. This ID is
the first 32 lowercase hexadecimal characters of the SHA-256 digest of the
ASCII token. The operator looks up the `flame.xflops.io/join-id` label,
requires exactly one matching Secret, verifies its owner and recomputes the
ID from the current token. It returns the namespace, Flame name and proof.

The proof uses the ASCII token as the HMAC-SHA256 key. The message is
`flame-join-v1`, the full `HOST:PORT/NAMESPACE/CLUSTER` endpoint and the
lowercase hexadecimal SHA-256 digest of the operator's DER-encoded TLS
certificate, separated by line feeds. The installer verifies the proof
against the certificate it received, then pins that certificate for
`POST /join` and all retries.
If verification fails, it withholds the token and private host enrollment key.

The operator checks the token against the requested namespace and cluster,
then returns a worker-specific kubeconfig over the pinned connection.
That identity can read its named worker and cluster and patch its own
worker status. It cannot read Secrets. Re-enrollment
also requires the existing host's private enrollment key. Disabled/deleting
worker credentials revoke independently of unrelated cluster errors.

Join tokens, enrollment keys and worker kubeconfigs are credentials. Restrict
Secret access and keep host state private. `--token TOKEN` can expose the
token through shell history and process arguments. On shared hosts, store
just the token in a private file with mode `0600`. Replace `--token TOKEN`
in the copied command with `--token-file FILE`, retaining the `--join` address.
Remove the file after enrollment.

## Publishing

Publishing credentials are encrypted Actions secrets and are used only by main
publication. PRs use read-only repository permissions and internal artifacts.
Release checksums detect corrupted artifact downloads; trust in the release
publisher and delivery of setup.sh remains necessary.
