# flmlet

`flmlet` reconciles one namespaced `FlameWorker` on an existing Linux systemd host.
SREs prepare workload runtimes, networking, and storage. Flmlet first installs
FEM through upstream `flame/setup.sh --join`, including its systemd units.
Flmlet defers service activation through the upstream `FLAME_SYSTEMCTL` hook,
then writes the cluster configuration and restarts FEM and the optional paired
object cache using systemctl. It stops and disables the object cache when it is
not requested.
Flmlet does not poll Flame package releases, install Kubernetes, or request
Kubernetes CSRs.

During reconciliation, flmlet uses the existing FLM node-inventory check to report
`FlameWorker.status.capacity` for its actual hostname when that node is Ready.
CPU is a core count, GPU is a device count (including zero), and memory is bytes.
Missing or malformed measurements remain unknown; they do not prevent registration.
Capacity clears when registration is lost, the worker is disabled, or reconciliation
fails and its status can still be written. The UI reads this worker status.

The operator renews a cluster join token every fifteen minutes. Copy the current
join command from **Settings → Join a node** in the UI and run it on the prepared
worker host. The command fetches the hosted installer, which uses the short
token to verify the operator's TLS certificate before sending credentials.
It then installs flmlet with a durable, worker-scoped local kubeconfig.
Renewing the cluster bootstrap token does not disrupt already joined workers.
Flames can share one `--join HOST:PORT` address. The installer discovers
the namespace and Flame using the token. Worker identity and status access
remain in that namespace. Workers cannot access other namespaces or client Secrets.
Keep tokens and the local kubeconfig private. The worker identity can read only
its own worker, read the selected FlameCluster, and patch its own status.

The generated FEM/FOC system services currently run as root. Both CRI and Host
shims are enabled by default (`cri,host`). The Host shim starts application
processes with FEM's OS identity, currently root. Select `--shims cri` at join
time or set `FlameWorker.spec.shims: [cri]` for CRI-only execution.
Therefore every principal allowed to submit Host-shim workloads, including
`flamepy.app` code, must be trusted as a host administrator. Such code can read
the root-owned worker kubeconfig and enrollment key, alter flmlet or systemd
units, and bypass later worker revocation. File modes and worker-scoped RBAC do
not isolate credentials from root workloads. Restrict FLM workload submission to
trusted administrators and isolate these hosts from untrusted workloads; this
release does not provide a tenant security boundary for Host-shim execution.

For slow GitHub release downloads, explicitly select an HTTPS accelerator for
the runtime archive and its checksum. The default remains the official GitHub
URLs. Use the address and token from the same Settings command.

```sh
curl -fsSL https://xflops.io/cluster/setup.sh | sudo env FLAME_GITHUB_MIRROR=https://gh-proxy.com/ sh -s -- \
  --join 'flm-mgr:30444' --token '<token>'
```

`sudo env` passes the setting to the root installer and its flmlet child;
assigning it only to `curl` or before `sudo` may not propagate it. A prefix such
as `https://gh-proxy.com/` or `https://ghproxy.net/` is prepended to the complete
official runtime archive and checksum URLs. Prefixes must use HTTPS and have no
credentials, query, or fragment; path prefixes are supported and a trailing slash is
normalized. This is a per-process opt-in, not a global proxy configuration.

Flmlet downloads the release checksum first, then verifies the downloaded archive
against it before extracting or executing the bundled upstream installer.
When a mirror is selected, both downloads use that mirror, which must be trusted
to supply the archive and checksum. The cluster join script still
comes from `https://xflops.io/cluster/setup.sh`; this option changes neither that
source nor SDK/Python download settings.

For manual diagnosis with already provisioned credentials:

```sh
flmlet --worker flm-worker-01 --namespace flame-1 \
  --kubeconfig /usr/local/flame/conf/flmlet/kubeconfig --check
flmlet --worker flm-worker-01 --namespace flame-1 \
  --kubeconfig /usr/local/flame/conf/flmlet/kubeconfig --once
```

`--prefix` defaults to `/usr/local/flame`; `--systemd-dir` defaults to
`/etc/systemd/system`. Without `--kubeconfig`, normal Kubernetes configuration
loading honors `KUBECONFIG`. Host paths and unit destinations are local CLI
settings; a worker resource cannot select them. Paths may contain internal spaces,
percent signs, and dollar signs, but quotes, backslashes, control characters,
parent traversal, and trailing whitespace are rejected before host changes. The daemon polls every ten
seconds. `--once` reports failure unless the worker becomes Ready (or is
intentionally disabled/absent and cleanup completes). `--check` reads current
resources and performs read-only host preflight, validating identity, trust,
and file/unit ownership before printing the desired configuration. A missing
runtime can be installed later; `--check` performs no installation.
The installer's `--configure` phase installs the runtime and upstream systemd
units if needed, then writes configuration and restarts the requested services.
Flmlet preserves upstream unit definitions, correcting literal percent escaping
in installation paths when needed, and writes worker-specific settings in
`<unit>.d/flmlet.conf` drop-ins.

Flmlet manages `flame-executor-manager.service`, the optional
`flame-object-cache.service`, and the volume node service when enabled. Managed unit
and drop-in ownership headers
identify the local namespace and worker. Foreign units or generated configuration are refused
unless `--adopt-existing` explicitly authorizes adoption. This flag is intended
for an SRE-controlled cutover and must not be set by tenants.

Private configuration is written atomically under `PREFIX/conf` as
`flame-cluster.yaml`, `flmlet-client.yaml`, and `flmlet.env`. Reconciliation
updates services only when configuration, selected binary version, or worker
`rolloutRevision` changes; it checks live service state and starts inactive
managed services every cycle. Other package configuration is retained. The
cache uses the worker's LAN address and a conservative 64 MiB LRU pool.

Changing `FlameWorker.spec.pythonVersion` reinstalls the selected runtime with
that Python version before switching service configuration. Flmlet records the
installed selection privately under `conf/flmlet/installed-python-version`.
Existing managed installations migrate from their previous `flmlet.env`
selection only when the requested `flamepy` SDK is present under the prefix's
`lib` or `lib64` Python site-packages directory. Missing SDK files trigger
installation, including when an older flmlet changed only the environment.
Adopted runtimes establish their baseline after verified SDK availability and
successful configuration. A pending installation retains its worker and path
ownership when its selected runtime or Python version changes, so retries and
rollbacks install the current selection before applying configuration.

FLM frontend and backend connections use HTTPS with endpoint-IP certificate
verification. The operator publishes only its public control-plane CA in
`FlameCluster.status.controlPlaneCa`; flmlet validates that certificate bundle and
writes `PREFIX/conf/flmlet/control-plane-ca.crt`. FEM configuration, the local
flmctl context, and SDK environment reference this trust file. No FLM server
private key or client identity is downloaded. The FEM YAML's empty certificate
and key path fields satisfy the engine's configuration format; its client TLS
implementation uses only the CA. Native FLM client authentication is not provided
by this configuration. Missing or malformed trust rejects read-only preflight
and installation before writes, and stops owned runtime services during normal
reconciliation. A valid CA change updates configuration and restarts services.
The optional paired object cache continues using private-LAN `grpc://` with no
cache TLS; SREs must restrict that network separately.

A pinned cluster version must match local `PREFIX/VERSION` or the installed
FEM's `--version`; a mismatch installs the selected version before configuration
and service restart. `latest` installs a missing runtime and otherwise retains
the existing runtime without looking for updates.
Readiness requires active services, the actual hostname Ready in FLM node
inventory, and TCP cache readiness when FOC is managed. Heartbeats and the
applied configuration hash are reported on `FlameWorker.status`.

## Volumes

Setting `FlameCluster.spec.volumes` enables `flame-volume-node.service` on each worker.
Prepare workers with `containerd.service`, `/usr/bin/ctr`, the local
`/run/containerd/containerd.sock` socket, and Linux NFS client support. The
node needs network access to the configured NFS export. Flmlet reuses images
from the `flame-volumes` containerd namespace and pulls missing images with
registry configuration from `/etc/containerd/certs.d`. Use a Flame runtime
with volume support. If a worker already has an older `latest` package
installed, update that package before enabling volumes.

The service runs `/nfsplugin` from the selected NFS image in a privileged
container with host networking. Flmlet configures FEM and the managed object
cache with the node socket at `/run/flame-volume-node/node.sock`. Provisioning
parameters stay in the Session Manager configuration. Upgrade flmlet on all
workers before adding [volume parameters](../docs/deployment.md#volumes) to
an existing FlameCluster. The service creates a shared bind mount at
`/var/lib/flame-volume-node` so NFS mounts appear at the same path for the plugin
and Flame. Flame stores its publication journals under that directory.

Drain workloads using volumes before removing `spec.volumes`. Flmlet then restarts
Flame services without their volume configuration and stops and disables the Node
service. Publication state and the shared mount root are retained.

Flmlet detects PCI devices from the worker's Linux sysfs and publishes them as
`FlameWorker.status.pciDevices`. Detection does not require lspci, an updated
Flame runtime, or successful worker registration. An empty inventory is
reported as an empty list. If sysfs is unavailable, the field is absent.

Flmlet also reports host CPU, memory, and GPU utilization in
`FlameWorker.status.usage` with each worker heartbeat. CPU uses Linux procfs
counter deltas, treating idle and I/O wait as idle. CPU is unavailable until a
second valid sample. Memory used is `MemTotal - MemAvailable`, in bytes. GPU
utilization is read per device from NVIDIA's `nvidia-smi` when installed and
from AMD's `gpu_busy_percent` sysfs attribute when supported. Unavailable GPU
readings are omitted. Missing measurements do not affect readiness.

Confirmed deletion/disable or explicit Kubernetes 401/403 revocation stops and
disables this worker's owned services. A missing referenced cluster
also stops them. Transport errors and server failures retain healthy services
and their last configuration. Revoked workers require a fresh operator-issued
join token to reconnect. Neither deletion nor revocation deletes local data.

Tests use an in-memory host/command runner and temporary files; they never invoke
host systemd. Run `cargo test -p flmlet` and `cargo clippy -p flmlet --all-targets`.

Runtime archive downloads allow up to 15 minutes, with a strict 15 minute
30 second process deadline covering retries. This accommodates slow links while
retaining TLS and release-checksum verification. The upstream installation step
has its own timeout.
