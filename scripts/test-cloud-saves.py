"""Run the Client lifecycle test with two device sessions on a disposable v0.9 Server."""
import argparse
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server_checkout", type=Path)
    parser.add_argument("server_binary", type=Path)
    parser.add_argument("--test-slot", type=Path, help="Optional synthetic or expressly approved test slot")
    args = parser.parse_args()
    test_name = "cloud_native_play_across_devices"
    build = subprocess.run(["cargo", "test", "--locked", "-p", "app-depot-core", "--lib",
                            "--no-run", "--message-format=json"], check=True, stdout=subprocess.PIPE, text=True)
    binary, = [item["executable"] for line in build.stdout.splitlines()
               if (item := json.loads(line)).get("executable") and item["target"]["name"] == "app_depot_core"]
    manifest = json.loads((args.server_checkout / "store/v3/recipes/org.oldunreal.unreal-gold.json").read_text())["userData"]
    with tempfile.TemporaryDirectory(prefix="app-depot-cloud-") as directory:
        root = Path(directory)
        assets = root / "web"
        assets.mkdir()
        (assets / "index.html").write_text("Loopback test")
        slot = root / "source.usa"
        slot.write_bytes(args.test_slot.read_bytes() if args.test_slot else b"synthetic slot")
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        origin = f"http://127.0.0.1:{port}"
        def request(method, route, body=None, token=None, headers=None):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
            try:
                conn.request(method, "/api/v1" + route, None if body is None else json.dumps(body),
                             {"Origin": origin, "Content-Type": "application/json",
                              **({"Authorization": "Bearer " + token} if token else {}), **(headers or {})})
                response = conn.getresponse()
                data = response.read()
                if response.status == 503 and route == "/health/ready":
                    raise ConnectionError("Disposable Server is starting")
                if response.status >= 300:
                    raise RuntimeError(f"{method} {route} returned {response.status}")
                return json.loads(data) if data else None, response.getheader("etag")
            finally:
                conn.close()

        server_env = {k: v for k, v in os.environ.items() if not k.startswith("APP_DEPOT_")}
        server = subprocess.Popen([args.server_binary.resolve(), "serve", "--mode", "production"],
                                  env={**server_env, "APP_DEPOT_DATA_ROOT": str(root / "store"),
                                       "APP_DEPOT_BIND": f"127.0.0.1:{port}", "APP_DEPOT_ASSETS": str(assets)},
                                  stdout=subprocess.PIPE, text=True)
        try:
            for line in server.stdout:
                event = json.loads(line)
                if event.get("event") == "initial_setup":
                    break
            else:
                raise RuntimeError("Server exited before isolated setup")
            def drain():
                for _ in server.stdout:
                    pass
            threading.Thread(target=drain, daemon=True).start()
            for _ in range(100):
                try:
                    request("GET", "/health/ready")
                    break
                except OSError:
                    time.sleep(.05)
            password = secrets.token_urlsafe(32)
            request("POST", "/setup", {"username": "admin", "password": password, "token": event["token"]})
            def device(name):
                return request("POST", "/auth/device-sessions", {"username": name, "password": password,
                               "device": {"deviceId": str(uuid.uuid4()), "name": "Test device",
                                          "platform": "Linux", "clientType": "test"}})[0]["token"]
            admin = device("admin")
            def create(route, body):
                return request("POST", route, body, admin, {"Idempotency-Key": str(uuid.uuid4())})[0]["id"]
            user = create("/users", {"username": "player", "password": password})
            app = create("/apps", {"name": "Disposable native lifecycle"})
            release = create(f"/apps/{app}/releases", {"buildPlatform": "linux/x86_64", "version": "v227k_15"})
            # The released Server fixture seeds publication in its own temporary database.
            with sqlite3.connect(root / "store/db/catalog.sqlite") as db:
                db.execute("UPDATE releases SET state='Published' WHERE id=?", (release,))
                db.execute("UPDATE apps SET state='Published',visibility='Public' WHERE id=?", (app,))
            route = f"/apps/{app}/declarations"
            request("PUT", route, {"data": {"appDepot": {"userData": manifest}}}, admin,
                    {"If-Match": request("GET", route, token=admin)[1]})
            server_id = request("GET", "/me", token=admin)[0]["serverId"]
            for direction in ["send", "receive"]:
                home = root / direction
                home.mkdir()
                values = {"ORIGIN": origin, "SERVER": server_id, "USER": user, "APP": app,
                          "RELEASE": release, "SESSION": device("player"), "DIRECTION": direction,
                          "SLOT": str(slot)}
                subprocess.run([binary, test_name, "--ignored"], check=True,
                               env={**os.environ, "HOME": str(home), "DBUS_SESSION_BUS_ADDRESS": "unix:path=/nonexistent",
                                    **{"APP_DEPOT_TEST_CLOUD_" + key: value for key, value in values.items()}})
            # A separate account starts with an existing installation and a
            # non-empty unclaimed slot, as on the original source device.
            recovery_user = create("/users", {"username": "returning", "password": password})
            recovery_home = root / "returning"
            recovery_home.mkdir()
            values = {"ORIGIN": origin, "SERVER": server_id, "USER": recovery_user, "APP": app,
                      "RELEASE": release, "SESSION": device("returning"), "DIRECTION": "recover", "SLOT": str(slot)}
            subprocess.run([binary, test_name, "--ignored"], check=True,
                           env={**os.environ, "HOME": str(recovery_home), "DBUS_SESSION_BUS_ADDRESS": "unix:path=/nonexistent",
                                **{"APP_DEPOT_TEST_CLOUD_" + k: v for k, v in values.items()}})
            portable = create("/apps", {"name": "Portable Windows progress"})
            release = create(f"/apps/{portable}/releases", {"version": "fixture", "buildPlatform": "windows/x86_64"})
            sources = [{"id": "slots", "type": "directory", "path": "My Games/Fixture/Saves",
                        "root": "winDocuments", "include": ["slot{digits}.osg"], "exclude": [], "depth": 1}]
            bindings = [{"id": runtime, "runtime": runtime, "platform": "windows/x86_64",
                         "hostPlatform": host, "formatId": "slots-v1", "status": "approved",
                         "mode": "observed", "sources": sources}
                        for runtime, host in [("native", "windows/x86_64"), ("proton", "linux/x86_64"), ("wine", "linux/x86_64")]]
            route = f"/apps/{portable}/declarations"
            group = {"id": "progress", "category": "progress", "title": "Progress", "recommended": True, "bindings": bindings}
            request("PUT", route, {"data": {"appDepot": {"userData": {"version": 1, "groups": [group]}}}}, admin,
                    {"If-Match": request("GET", route, token=admin)[1]})
            with sqlite3.connect(root / "store/db/catalog.sqlite") as db:
                db.execute("UPDATE releases SET state='Published' WHERE id=?", (release,))
                db.execute("UPDATE apps SET state='Published',visibility='Public' WHERE id=?", (portable,))
            enrollment_user = create("/users", {"username": "enrollment", "password": password})
            def set_status(status):
                bindings[1]["status"] = status
                request("PUT", route, {"data": {"appDepot": {"userData": {"version": 1, "groups": [group]}}}}, admin,
                        {"If-Match": request("GET", route, token=admin)[1]})
            set_status("candidate")
            for direction in ["first", "empty", "identical", "unresolved", "divergent"]:
                home = root / ("proton-" + direction)
                steam = home / ".local/share/Steam/steamapps"
                launcher = steam / "common/Fixture/proton"
                container = steam / "common/Container/_v2-entry-point"
                for path in [launcher, container]:
                    path.parent.mkdir(parents=True)
                    path.write_text("#!/bin/sh\nexit 0\n")
                    path.chmod(0o755)
                (launcher.parent / "toolmanifest.vdf").write_text('"require_tool_appid" "1"')
                (steam / "appmanifest_1.acf").write_text('"installdir" "Container"')
                ready = home / "waiting-for-approval"
                values = {"ORIGIN": origin, "SERVER": server_id, "USER": enrollment_user, "APP": portable,
                          "RELEASE": release, "SESSION": device("enrollment"), "DIRECTION": "proton-" + direction,
                          "PROTON": str(launcher), "READY": str(ready), "SLOT": str(slot)}
                with subprocess.Popen([binary, test_name, "--ignored"],
                                      env={**os.environ, "HOME": str(home), "XDG_DATA_HOME": str(home / ".local/share"),
                                           "DBUS_SESSION_BUS_ADDRESS": "unix:path=/nonexistent",
                                           **{"APP_DEPOT_TEST_CLOUD_" + k: v for k, v in values.items()}}) as process:
                    if direction == "first":
                        deadline = time.monotonic() + 45
                        while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
                            time.sleep(0.05)
                        if ready.exists():
                            set_status("approved")
                            ready.unlink()
                    if process.wait(timeout=60):
                        raise RuntimeError(f"Proton enrollment failed on {direction}")
            values = {"ORIGIN": origin, "SERVER": server_id, "USER": user, "APP": portable,
                      "RELEASE": release, "SESSIONS": json.dumps([device("player") for _ in range(4)])}
            subprocess.run([binary, "portable_device_transfers", "--ignored"], check=True,
                           env={**os.environ, **{"APP_DEPOT_TEST_CLOUD_" + k: v for k, v in values.items()}})
        finally:
            server.terminate()
            server.wait(timeout=15)
            server.stdout.close()


if __name__ == "__main__":
    main()
