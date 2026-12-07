#!/usr/bin/env python3
"""Exercise Flame Cluster's live volume controller, worker mount and console."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time
from urllib.request import urlopen
import uuid

import flamepy
from flamepy.core.types import FlameClientTls


SERVICE_PATH = "/tmp/flame-ci-volumes.py"
MOUNT_PATH = "/mnt/flame-ci-volumes"
MARKER_FILE = "worker-marker"
NFS_DRIVER = "nfs"


class VolumeService(flamepy.FlameService):
    def on_session_enter(self, context):
        (mount,) = context.volumes.values()
        assert mount.mount_path == MOUNT_PATH and not mount.read_only, mount
        assert mount.source and mount.source != mount.mount_path, mount
        self.source = Path(mount.source)
        # The Host shim receives the actual published source from FEM.
        filesystem = subprocess.check_output(
            ["findmnt", "--noheadings", "--output", "FSTYPE", "--mountpoint", self.source],
            text=True,
            timeout=10,
        ).strip()
        assert filesystem in {"nfs", "nfs4"}, filesystem
        self.filesystem = filesystem

    def on_task_invoke(self, context):
        request = json.loads(context.input)
        marker = self.source / MARKER_FILE
        if request["write"]:
            marker.write_text(request["marker"])
        return json.dumps(
            {
                "worker": socket.gethostname(),
                "filesystem": self.filesystem,
                "marker": marker.read_text(),
            }
        ).encode()

    def on_session_leave(self):
        pass


def wait_for(description, condition, timeout=60):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := condition():
            return result
        time.sleep(1)
    raise AssertionError(f"Timed out waiting for {description}")


def ready_volume(client, name):
    volume = client.get_volume(name)
    assert volume.state != flamepy.VolumeState.FAILED, volume.events
    return volume if volume.state == flamepy.VolumeState.READY else None


def cleanup_session(client, session, app):
    client.close_session(session.id)
    wait_for(
        "FEM to release the volume mount",
        lambda: not any(
            row.status.volumes
            for row in client.list_executors(flamepy.ExecutorFilter(application=app))
        ),
    )
    client.delete_session(session.id)


def cleanup_volume(client, name, export):
    client.delete_volume(name)
    wait_for(
        "the volume controller to delete the volume",
        lambda: not client.list_volumes(flamepy.VolumeFilter(names=[name])),
    )
    assert not export.exists(), f"Volume controller left data in {export}"


def console_page(base, connection):
    with urlopen(
        f"{base}/api/connections/{connection}/volumes?page=1&pageSize=100", timeout=15
    ) as response:
        page = json.load(response)
    assert page["page"] == 1 and page["pageSize"] == 100 and not page["hasNext"], page
    return page


def check_browser(base, name, report):
    ui = Path(__file__).resolve().parents[1] / "flame-ui"
    subprocess.run(
        [
            "npx", "playwright", "test", "tests/live-volumes.spec.js",
            "--workers=1", "--reporter=line,json", "--output=test-results/volumes",
        ],
        cwd=ui,
        env={
            **os.environ,
            "FLAME_E2E_URL": base,
            "E2E_VOLUME_NAME": name,
            "PLAYWRIGHT_JSON_OUTPUT_FILE": str(report.resolve()),
        },
        check=True,
        timeout=60,
    )
    stats = json.loads(report.read_text())["stats"]
    assert stats["expected"] == 1 and not any(
        stats[state] for state in ("unexpected", "skipped", "flaky")
    ), stats


def exercise(args):
    name = f"flame-ci-volume-{uuid.uuid4().hex[:12]}"
    with ExitStack() as connection:
        client = flamepy.connect(args.endpoint, FlameClientTls(ca_file=str(args.ca_file)))
        connection.callback(client.close)
        with ExitStack() as resources:
            created = client.create_volume(
                flamepy.VolumeAttributes(
                    name=name,
                    driver=NFS_DRIVER,
                    parameters={
                        "server": args.nfs_server,
                        "share": args.nfs_share,
                        "onDelete": "delete",
                        "mountPermissions": "0777",
                    },
                )
            )
            export = args.export_dir / str(uuid.UUID(created.id))
            resources.callback(cleanup_volume, client, name, export)
            volume = wait_for("the NFS volume to become Ready", lambda: ready_volume(client, name))
            assert volume.id == created.id and volume.driver_name, volume
            assert export.is_dir(), f"Volume controller did not provision {export}"

            client.register_application(
                name,
                flamepy.ApplicationAttributes(
                    shim=flamepy.Shim.HOST,
                    command="/usr/bin/python3",
                    arguments=[SERVICE_PATH, "--service"],
                    delay_release=2,
                    max_instances=1,
                ),
            )
            resources.callback(client.unregister_application, name)
            session = client.create_session(
                flamepy.SessionAttributes(
                    application=name,
                    max_instances=1,
                    resreq=flamepy.ResourceRequirement(cpu=1, memory=128 * 1024**2),
                    volumes={name: flamepy.VolumeMount(mount_path=MOUNT_PATH)},
                ),
            )
            resources.callback(cleanup_session, client, session, name)
            marker = uuid.uuid4().hex
            for write, timeout in ((True, 60), (False, 30)):
                request = json.dumps({"write": write, "marker": marker}).encode()
                observed = json.loads(session.submit(request).result(timeout=timeout))
                assert observed["worker"] == args.worker and observed["marker"] == marker, observed
                assert observed["filesystem"] in {"nfs", "nfs4"}, observed
            assert (export / MARKER_FILE).read_text() == marker

            matches = [
                row for row in console_page(args.console, "flame-1")["items"] if row["name"] == name
            ]
            (row,) = matches
            assert row["id"] == volume.id and row["state"] == "Ready", row
            assert row["driver"] == NFS_DRIVER and row["driverName"] == volume.driver_name, row
            assert row["readOnly"] is False, row
            assert all(row["name"] != name for row in console_page(args.console, "flame-2")["items"])
            check_browser(
                args.console, name, args.results.with_name("live-volumes-browser-results.json")
            )

        assert all(row["name"] != name for row in console_page(args.console, "flame-1")["items"])
    args.results.write_text(
        json.dumps(
            {
                "name": name,
                "id": volume.id,
                "worker": args.worker,
                "filesystem": observed["filesystem"],
                "isolatedConsoleListing": True,
                "liveBrowser": True,
                "backendDeleted": True,
            },
            indent=2,
        ) + "\n"
    )
    print(f"Verified NFS volume lifecycle, worker I/O, and console isolation for {name}.")


def main():
    if sys.argv[1:] == ["--service"]:
        flamepy.run(VolumeService())
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", required=True)
    parser.add_argument("--nfs-server", required=True)
    parser.add_argument("--nfs-share", required=True)
    parser.add_argument("--export-dir", type=Path, required=True)
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--ca-file", type=Path, required=True)
    parser.add_argument("--console", required=True)
    parser.add_argument("--results", type=Path, required=True)
    exercise(parser.parse_args())


if __name__ == "__main__":
    main()
