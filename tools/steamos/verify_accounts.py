"""Exercise shared account isolation and the Decky CLI against an isolated real Server."""
import argparse
import hashlib
import http.client
import http.server
import threading
from urllib.parse import urlsplit
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import tempfile
import time
from urllib.request import ProxyHandler, Request, build_opener

from verify_first_play import request, set_with_etag, wait_ready


class TransferGate(http.server.BaseHTTPRequestHandler):
    """Hold the real HTTP response until the client has switched accounts."""
    def forward(self):
        upstream=http.client.HTTPConnection(self.server.upstream,timeout=20)
        try:
            body=self.rfile.read(int(self.headers.get("Content-Length",0)))
            headers={key:value for key,value in self.headers.items() if key.lower() not in ("connection","host")}
            upstream.request(self.command,self.path,body,headers)
            response=upstream.getresponse()
            self.send_response(response.status)
            for key,value in response.getheaders():
                if key.lower() not in ("connection","transfer-encoding"):
                    self.send_header(key,value)
            self.end_headers()
            if self.path.endswith("/content") and not self.server.release.is_set():
                self.server.started.set()
                if not self.server.release.wait(20): return
            while chunk:=response.read(65536):
                self.wfile.write(chunk)
        except (ConnectionResetError,BrokenPipeError,ConnectionRefusedError):
            pass
        finally:
            upstream.close()

    do_GET=do_POST=do_PUT=do_DELETE=forward
    def log_message(self,*_args):
        pass


def run(server_bin, client_bin, root):
    store = root / "server"
    store.mkdir()
    args = ["--namespace", str(store), "--instance", "accounts"]
    subprocess.run([server_bin, "init-dev", *args], check=True, stdout=subprocess.DEVNULL)
    with (root / "server.log").open("w") as log:
        server = subprocess.Popen([server_bin, "serve", *args, "--mode", "dev",
                                   "--bind", "127.0.0.1:0"], stdout=log, stderr=log)
    try:
        origin, setup = wait_ready(server, root / "server.log")
        opener = build_opener(ProxyHandler({}))
        def api(method, path, body=None, token=None, **headers):
            if token:
                headers["Authorization"] = "Bearer " + token
            return request(opener, origin, method, path, body, headers)

        password = secrets.token_urlsafe(28)
        api("POST", "/setup", {"username":"admin","password":password,"token":setup})
        def login(name):
            import uuid
            return api("POST", "/auth/device-sessions",
                       {"username":name, "password":password, "device":{
                           "deviceId": str(uuid.uuid4()), "name":"Fixture", "clientType":"test","platform":"linux"}})["token"]
        admin = login("admin")
        for name in ("alice","bob"):
            api("POST","/users",{"username":name,"password":password,"publishPermission":True},
                admin, **{"Idempotency-Key":name})
        alice, bob = login("alice"), login("bob")
        alice_app = api("POST","/apps",{"name":"Alice private"},alice,**{"Idempotency-Key":"alice-app"})["id"]
        bob_app = api("POST","/apps",{"name":"Bob private"},bob,**{"Idempotency-Key":"bob-app"})["id"]
        env = {k:v for k,v in os.environ.items() if not k.startswith("APP_DEPOT_")}
        env.update(HOME=str(root), XDG_DATA_HOME=str(root/"xdg"), DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
        def cli(*args, data=None, success=True):
            p = subprocess.run([client_bin,"--library-data",str(root/"client"),*args],
                               env=env,input=data,capture_output=True,text=True,timeout=30)
            assert (p.returncode==0)==success,(args[0:2],p.returncode)
            if success and p.stdout.strip(): return json.loads(p.stdout)
        proxy=http.server.ThreadingHTTPServer(("127.0.0.1",0),TransferGate)
        proxy.upstream=urlsplit(origin).netloc
        proxy.started=threading.Event()
        proxy.release=threading.Event()
        thread=threading.Thread(target=proxy.serve_forever,daemon=True)
        thread.start()
        client_origin=f"http://127.0.0.1:{proxy.server_port}"
        profile = cli("--json","profile","add","fixture",client_origin)["id"]
        def sign(name):
            return cli("decky","password-login",profile,data=json.dumps({"username":name,"password":password}))["userId"]
        def sync():
            return cli("decky","sync",profile)
        def names(rows):
            return {r["name"] for r in rows}
        # A single ordinary publisher owns this private File fixture.
        payload = b"account isolation test" * 512000
        uploaded=api("POST","/uploads",{"mode":"BareFile","target":{"newAppName":"Private download"},
                     "file":{"size":len(payload),"sha256":hashlib.sha256(payload).hexdigest()}},alice,
                     **{"Idempotency-Key":"transfer"})
        path="/uploads/"+uploaded["id"]
        api("PUT",path+"/files/"+uploaded["file"]["fileId"],payload,alice,
            **{"Content-Type":"application/octet-stream","Content-Range":f"bytes 0-{len(payload)-1}/{len(payload)}"})
        artifact=api("POST",path+"/finalize",token=alice,**{"Idempotency-Key":"transfer-commit"})
        release_path = "/releases/" + artifact["releaseId"]
        with opener.open(Request(origin + "/api/v1" + release_path,
                                 headers={"Authorization": "Bearer " + alice}), timeout=10) as response:
            etag = response.headers["ETag"]
        api("POST", release_path + "/publish", token=alice,
            **{"If-Match": etag, "Idempotency-Key": "publish-private"})
        alice_id = sign("alice")
        assert names(sync()) == {"Alice private","Private download"}
        credentials = root / ".app-depot-device-credentials"
        entries = list(credentials.iterdir())
        assert credentials.stat().st_mode & 0o777 == 0o700
        assert len(entries) == 1 and entries[0].stat().st_mode & 0o777 == 0o600
        entry = entries[0]
        entry.chmod(0o644)
        cli("decky", "private-library", profile, success=False)
        entry.chmod(0o600)
        saved = credentials / "fixture-original"
        entry.rename(saved)
        entry.symlink_to(saved)
        cli("decky", "private-library", profile, success=False)
        entry.unlink()
        saved.rename(entry)
        assert names(row for row in cli("decky","catalog",profile) if row["shortcutEligible"]) == {"Private download"}
        assert cli("decky","shortcut-name",profile,artifact["appId"]) == "Private download"
        cli("decky","preference",profile,alice_id,alice_app,"true","true")
        assert api("GET","/me/library/preferences",token=alice)["items"] == [
            {"appId":alice_app,"favorite":True,"hidden":True}]
        dl=("--json","--profile",profile,"download")
        with subprocess.Popen([client_bin,"--library-data",str(root/"client"),*dl,"start",artifact["releaseId"],artifact["associationId"]],
                              env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True) as transfer:
            try:
                assert proxy.started.wait(15)
                bob_id=sign("bob")
            finally:
                proxy.release.set()
            out,_=transfer.communicate(timeout=20)
            assert transfer.returncode==0
            paused=json.loads(out)
            assert paused["state"]=="Paused" and paused["progress"]>0
        assert cli("decky","catalog",profile)==[]
        assert names(sync())=={"Bob private"}
        assert cli("decky","shortcut-name",profile,artifact["appId"]) is None
        cli("decky","play",profile,artifact["appId"],success=False)
        cli("decky","preference",profile,alice_id,alice_app,"false","false",success=False)
        assert not cli(*dl,"jobs")
        cli(*dl,"resume",paused["id"],success=False)
        assert not api("GET","/me/library/preferences",token=bob)["items"]
        assert names(cli("decky","private-library",profile)["apps"])=={"Bob private"}
        # Revoke the client device alone; the separate ordinary session remains active.
        sessions=api("GET","/me/sessions",token=bob)["items"]
        device=next(d for d in sessions if d.get("clientType")=="decky")
        api("DELETE","/me/sessions/"+device["id"],token=bob)
        cli("decky","sync",profile,success=False)
        assert cli("decky","catalog",profile)==[]
        assert api("GET","/me",token=bob)["userId"]==bob_id
        cli("decky","logout",profile)
        set_with_etag(opener,origin,admin,"/settings",{"anonymousReadEnabled":False})
        cli("decky","sync",profile,success=False)
        set_with_etag(opener,origin,admin,"/settings",{"anonymousReadEnabled":True})
        assert sync()==[]
        assert sign("alice")==alice_id
        assert any(row["hidden"] for row in sync())
        # Revoke an already-authorized response while its bytes are in flight.
        # A complete response still needs a current owner before CAS publication.
        proxy.started.clear()
        proxy.release.clear()
        with subprocess.Popen([client_bin, "--library-data", str(root / "client"), *dl,
                               "resume", paused["id"]], env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as transfer:
            try:
                assert proxy.started.wait(15)
                server_id = api("GET", "/capabilities")["serverId"]
                current = cli("--profile", profile, "account", "whoami", server_id)
                assert current["userId"] == alice_id
                api("DELETE", "/me/sessions/" + current["session"]["id"], token=alice)
            finally:
                proxy.release.set()
            transfer.communicate(timeout=20)
            assert transfer.returncode != 0
        assert sign("alice") == alice_id
        sync()
        job = next(j for j in cli(*dl, "jobs") if j["id"] == paused["id"])
        assert job["state"] == "Paused" and job["progress"] >= paused["progress"]
        recovered=cli(*dl,"resume",paused["id"])
        assert recovered["state"]=="Completed" and recovered["id"]==paused["id"]
        assert cli("decky","logout",profile)["revoked"]
        for outcome in ("cancel","deny","expire","approve"):
            with subprocess.Popen([client_bin,"--library-data",str(root/"client"),"decky","pair",profile],
                                  env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True) as pairing:
                challenge=json.loads(pairing.stdout.readline())
                assert set(challenge)=={"verification","code"}
                if outcome=="cancel":
                    pairing.terminate()
                    pairing.wait(timeout=10)
                    continue
                if outcome=="expire":
                    databases=list(store.rglob("catalog.sqlite"))
                    assert len(databases)==1
                    with sqlite3.connect(databases[0]) as db:
                        db.execute("UPDATE device_authorizations SET expires_at=unixepoch()-1 WHERE state='pending'")
                else:
                    api("POST","/auth/quick-connect/decision",{"code":challenge["code"],"approve":outcome=="approve"},alice)
                start=time.monotonic()
                out,_=pairing.communicate(timeout=20)
                assert time.monotonic()-start>=4
                if outcome=="approve":
                    assert pairing.returncode==0 and json.loads(out)["userId"]==alice_id
                    assert any(row["hidden"] for row in sync())
                else:
                    assert pairing.returncode!=0
        server.terminate()
        server.wait(timeout=10)
        assert not cli("decky","logout",profile)["revoked"]
        assert cli("decky","catalog",profile)==[]
        with sqlite3.connect(root/"client"/"library.sqlite") as db:
            assert db.execute("pragma integrity_check").fetchone()==("ok",)
        print("PASS Alice, Bob, Guest, revocation, cache isolation and personal preferences")
    finally:
        if "proxy" in locals():
            proxy.release.set()
            proxy.shutdown()
            proxy.server_close()
        server.terminate()
        server.wait(timeout=10)


if __name__=="__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("--server",type=Path,required=True)
    parser.add_argument("--client",type=Path,required=True)
    args=parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.server.resolve(),args.client.resolve(),Path(tmp))
