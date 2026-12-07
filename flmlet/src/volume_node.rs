use crate::{Result, Settings};

pub const SERVICE: &str = "flame-volume-node.service";
pub const SOCKET: &str = "/run/flame-volume-node/node.sock";
pub const VOLUME_ROOT: &str = "/var/lib/flame-volume-node";
pub const DOCKER: &str = "/usr/bin/docker";
const LOCAL_DOCKER: &str = "--host=unix:///var/run/docker.sock";
pub const HOST_TOOLS: [&str; 5] = [
    DOCKER,
    "/bin/sh",
    "/usr/bin/mount",
    "/usr/bin/mountpoint",
    "/usr/bin/timeout",
];

pub fn unit(settings: &Settings, image: &str) -> Result<String> {
    flame_api::validation::volume_image(image)?;
    Ok(format!(
        "{}[Unit]
Description=Flame NFS volume node
Wants=network-online.target
Requires=docker.service
After=docker.service network-online.target

[Service]
Type=exec
RuntimeDirectory=flame-volume-node
RuntimeDirectoryMode=0700
StateDirectory=flame-volume-node
StateDirectoryMode=0700
ExecStartPre=/bin/sh -ec 'if ! /usr/bin/mountpoint -q {VOLUME_ROOT}; then /usr/bin/mount --bind {VOLUME_ROOT} {VOLUME_ROOT}; fi; /usr/bin/mount --make-rshared {VOLUME_ROOT}'
ExecStartPre=/usr/bin/rm -f {SOCKET}
ExecStart={DOCKER} {LOCAL_DOCKER} run --rm --cidfile=/run/flame-volume-node/container.id --privileged --network=host --mount type=bind,src=/run/flame-volume-node,dst=/volume-driver --mount type=bind,src={VOLUME_ROOT},dst={VOLUME_ROOT},bind-propagation=rshared {image} --endpoint=unix:///volume-driver/node.sock --nodeid=%H
ExecStartPost=/usr/bin/timeout 60 /bin/sh -ec 'until test -S {SOCKET}; do /usr/bin/sleep 1; done'
ExecStopPost=-/bin/sh -c 'if test -s /run/flame-volume-node/container.id; then {DOCKER} {LOCAL_DOCKER} rm -f \"$$(/usr/bin/cat /run/flame-volume-node/container.id)\"; fi'
Restart=on-failure
RestartSec=5s
TimeoutStopSec=20s

[Install]
WantedBy=multi-user.target
",
        settings.header()
    ))
}
