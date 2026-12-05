import asyncio
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import stat
import os
import subprocess
import shlex
import sys
import tempfile
import threading
import unittest
from unittest.mock import AsyncMock, patch
from urllib.error import HTTPError
from urllib.request import Request
from zipfile import ZipFile, ZipInfo

import vdf

import installer
import main
import package


PROFILE = "10000000-0000-0000-0000-000000000000"
OTHER = "10000000-0000-0000-0000-000000000001"
APP = "20000000-0000-0000-0000-000000000000"
ACCOUNT = "111"
ID = 0x80000004


class ReleaseDiscoveryTests(unittest.TestCase):
    @staticmethod
    def entry(version, **fields):
        tag = f"decky-v{version}"
        assets = [
            {"name": name, "state": "uploaded", "size": 10,
             "browser_download_url": f"https://github.com/{main.RELEASE_REPOSITORY}/releases/download/{tag}/{name}"}
            for name in (f"AppDepot-Decky-v{version}-x86_64.zip", "SHA256SUMS",
                         f"AppDepot-Decky-Installer-v{version}.py", "AppDepot-Decky-Installer.desktop")
        ]
        return {"tag_name": tag, "draft": False, "assets": assets, "body": "Notes", **fields}

    def test_official_complete_beta_releases_only(self):
        wrong_url = self.entry("1.0.0-beta.1")
        wrong_url["assets"][0]["browser_download_url"] = "https://example.org/replacement"
        incomplete = self.entry("1.0.0-beta.2")
        incomplete["assets"].pop()
        rows = [self.entry("0.4.0-beta.2"), self.entry("0.4.0-beta.11"),
                self.entry("2.0.0-beta.1", draft=True), self.entry("0.4.0-beta.012"),
                self.entry("9.0.0-beta.1", tag_name="v9.0.0"), incomplete, wrong_url]
        self.assertEqual(main.newest_release(rows), {"version": "0.4.0-beta.11", "notes": "Notes"})

    def test_walks_past_desktop_releases(self):
        pages = [[{"tag_name": "v1"}] * 50, [self.entry("0.5.0-beta.1")]]
        with patch.object(main, "urlopen", side_effect=[io.BytesIO(json.dumps(p).encode()) for p in pages]):
            self.assertTrue(main.check_releases("0.4.0-beta.11")["newer"])


class ConnectionTests(unittest.IsolatedAsyncioTestCase):
    async def test_only_recent_missing_game_display_is_reported(self):
        plugin = main.Plugin()
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {"XDG_STATE_HOME": tmp}):
            path = Path(tmp) / "app-depot-decky/last-launch.json"
            path.parent.mkdir()
            self.assertIsNone(await plugin.launch_issue())
            path.write_text('{"exitCode":9,"stage":"exited"}')
            self.assertIsNone(await plugin.launch_issue())
            path.write_text('{"exitCode":9,"stage":"steam_game_display_unavailable"}')
            self.assertEqual(await plugin.launch_issue(), str(path.stat().st_mtime_ns))
            os.utime(path, (1, 1))
            self.assertIsNone(await plugin.launch_issue())

    async def test_rpc_reports_expected_errors_and_hides_exception_details(self):
        plugin = main.Plugin()

        async def rejected(*_):
            raise main.RpcFailure("anonymous_reading_disabled")

        plugin.test = rejected
        self.assertEqual(await plugin.request("test", "http://test.local", "", True),
                         {"ok": False, "code": "anonymous_reading_disabled"})

        async def broken():
            raise RuntimeError("fixture secret and private path")

        plugin.discover = broken
        with self.assertLogs("main", level="WARNING") as logs:
            self.assertEqual(await plugin.request("discover"), {"ok": False, "code": "internal"})
        self.assertNotIn("fixture secret", str(logs.output))
        self.assertEqual(await plugin.request("_rust"), {"ok": False, "code": "internal"})


    async def test_about_reports_plugin_version_and_has_no_update_rpc(self):
        plugin = main.Plugin()
        with tempfile.TemporaryDirectory() as root:
            plugin.plugin = Path(root)
            plugin.ledger = Path(root) / "bindings.json"
            plugin.lock = asyncio.Lock()
            (plugin.plugin / "package.json").write_text(json.dumps({
                "name": "app-depot-decky", "version": "0.1.0-beta.6",
            }))

            async def rust(*args):
                self.assertEqual(args, ("decky", "status"))
                return {"version": "0.1.3", "profiles": []}

            plugin._rust = rust
            self.assertEqual(await plugin.request("status"), {
                "ok": True, "value": {"version": "0.1.0-beta.6", "coreVersion": "0.1.3", "profiles": [], "privacyPending": 0},
            })
            for operation in ("check_update", "verify_update", "update_progress"):
                self.assertEqual(await plugin.request(operation), {"ok": False, "code": "internal"})


class ShortcutTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.plugin = main.Plugin()
        self.plugin.home = self.root
        self.plugin.plugin = self.root / "plugin"
        self.plugin.data = self.root / "private"
        self.plugin.data.mkdir()
        self.plugin._shortcut_name_matches = AsyncMock(return_value=True)
        self.plugin.lock = asyncio.Lock()
        self.plugin.ledger = self.plugin.data / "bindings.json"
        self.config = self.plugin._config(ACCOUNT)
        self.config.mkdir(parents=True)
        (self.config / "grid").mkdir()
        self.path = self.config / "shortcuts.vdf"
        self.foreign = {"appid": -3, "AppName": "Foreign", "Exe": "foreign", "LaunchOptions": "user settings"}
        self.write(self.foreign)

    def write(self, *rows):
        self.path.write_bytes(vdf.binary_dumps({"shortcuts": dict(zip(map(str, range(len(rows))), rows))}))

    def owned(self, plan, name="Same", ident=ID):
        return {"appid": ident - (1 << 32), "AppName": name,
                "Exe": f'"{plan["target"]}"', "LaunchOptions": plan["options"]}

    async def test_pending_readback_restart_profiles_and_renames(self):
        before = self.path.read_bytes()
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        self.assertEqual(plan["action"], "create")
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual((await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same"))["action"], "pending")
        await self.plugin.acknowledge(ACCOUNT, PROFILE, APP, ID)
        self.assertEqual(await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same"),
                         {"action": "inspect", "appid": ID})
        live = dict(appid=ID, appname="Same", exe=f'"{plan["target"]}"',
                    startdir=f'"{Path(plan["target"]).parent}"', launchoptions=plan["options"])
        self.assertEqual(await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same", live),
                         {"action": "keep", "appid": ID})
        self.assertEqual((await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Rename", live))["action"], "rename")
        live["appname"] = "Rename"
        self.assertEqual((await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Rename", live))["action"], "keep")
        live["appname"] = "User override"
        self.assertEqual((await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Other", live))["action"], "keep")
        other = await self.plugin.shortcut(ACCOUNT, OTHER, APP, "Same")
        self.assertEqual(other["action"], "create")
        self.assertNotEqual(other["target"], plan["target"])

    async def test_catalog_login_logout_reconnect_and_access_loss(self):
        plugin = self.plugin
        rows = [{"id": APP, "shortcutEligible": True, "stale": False}]
        plugin._rust = AsyncMock(return_value=rows)
        await plugin.catalog(PROFILE, True)
        plan = await plugin.shortcut(ACCOUNT, PROFILE, APP, "Private game")
        self.write(self.foreign, self.owned(plan, "Private game"))
        await plugin.shortcut(ACCOUNT, PROFILE, APP, "Private game")
        self.assertEqual(await plugin.binding(ACCOUNT, PROFILE, APP), ID)
        await plugin.logout(PROFILE)
        self.assertTrue(next(iter(plugin._load().values()))["privacyPending"])
        plugin._rust.side_effect = main.RpcFailure("authentication_required")
        with self.assertRaises(main.RpcFailure):
            await plugin.catalog(PROFILE, True)
        plugin._rust.side_effect = None
        await plugin.catalog(PROFILE, True)
        self.assertNotIn("privacyPending", next(iter(plugin._load().values())))
        self.assertEqual(await plugin.binding(ACCOUNT, PROFILE, APP), ID)
        plugin._rust.return_value = []
        await plugin.catalog(PROFILE, True)
        self.assertTrue(next(iter(plugin._load().values()))["privacyPending"])
        plugin.pair_result = {"state": "idle"}
        reset = await plugin.reset(ACCOUNT)
        self.assertEqual([row["appid"] for row in reset["shortcuts"]], [ID])
        self.assertFalse(plugin._load())
        self.write(self.foreign)
        plugin._rust.return_value = [{"id": OTHER, "shortcutEligible": True, "stale": False}]
        await plugin.catalog(OTHER, True)
        other = await plugin.shortcut(ACCOUNT, OTHER, OTHER, "New server game")
        self.assertEqual(other["action"], "create")
        self.assertNotEqual(plan["target"], other["target"])
        self.assertEqual(main.read_shortcuts(self.path)[0]["appname"], "Foreign")

    async def test_private_binding_cleanup_waits_for_live_and_disk_ownership(self):
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        self.write(self.foreign, self.owned(plan))
        await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        ledger = self.plugin._load()
        binding = next(iter(ledger.values()))
        binding["privacyPending"] = True
        image = self.config/"grid"/f"{ID}p.png"
        image.write_bytes(b"managed artwork")
        binding["artwork"]={"steam.grid.vertical":{"digest":hashlib.sha256(image.read_bytes()).hexdigest()}}
        self.plugin._save(ledger)
        observe=dict(appid=ID,appname="Same",exe=plan["target"],launchoptions=plan["options"])
        with self.assertRaises(main.RpcFailure):
            await self.plugin.privacy_cleanup(ACCOUNT,PROFILE,APP,{**observe,"exe":"foreign"})
        self.assertTrue(image.exists())
        self.assertTrue(await self.plugin.privacy_cleanup(ACCOUNT,PROFILE,APP,observe))
        self.write(self.foreign,self.owned(plan,"App Depot"))
        self.assertFalse(await self.plugin.privacy_cleanup(ACCOUNT,PROFILE,APP,{**observe,"appname":"App Depot"}))
        self.assertFalse(image.exists())
        self.assertTrue(next(iter(self.plugin._load().values()))["anonymized"])
        self.assertEqual(await self.plugin.binding(ACCOUNT, PROFILE, APP), ID)
        self.plugin._shortcut_name_matches.return_value=False
        with self.assertRaises(main.RpcFailure):
            await self.plugin.shortcut(ACCOUNT,OTHER,APP,"Alice private")

    async def test_repair_beta2_disk_fingerprint_and_resume_without_recreating(self):
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App")
        await self.plugin.acknowledge(ACCOUNT, PROFILE, APP, ID)
        ledger = self.plugin._load()
        binding = next(iter(ledger.values()))
        del binding["initializing"]
        self.plugin._save(ledger)
        target = plan["target"]
        cwd = str(Path(target).parent)
        damaged = {"appid": ID, "appname": 'play"', "exe": f'""{target}""',
                   "startdir": f'"{cwd}/', "launchoptions": ""}
        with self.assertRaisesRegex(main.RpcFailure, "shortcut_(ownership|unconfirmed)"):
            await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App", damaged)
        disk = dict(damaged, appid=ID - (1 << 32))
        self.write(self.foreign, disk)
        before = self.path.read_bytes()
        planned = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App", damaged)
        self.assertEqual(planned["action"], "setup")
        self.assertEqual(planned["appid"], ID)
        self.assertEqual(planned["fields"], {"appname": "Fixture App", "exe": f'"{target}"',
                                             "startdir": f'"{cwd}"', "launchoptions": plan["options"]})
        partial = {**damaged, "exe": f'"{target}"'}
        resumed = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App", partial)
        self.assertNotIn("exe", resumed["fields"])
        with self.assertRaisesRegex(main.RpcFailure, "shortcut_changed"):
            await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App",
                                       {**partial, "appname": "My custom name"})
        completed = {**damaged, **planned["fields"]}
        self.assertEqual(await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Fixture App", completed),
                         {"action": "keep", "appid": ID})
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(await self.plugin.binding(ACCOUNT, PROFILE, APP), ID)

    async def test_collision_and_missing_marker(self):
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        await self.plugin.acknowledge(ACCOUNT, PROFILE, APP, ID)
        foreign = {key.lower(): value for key, value in {**self.foreign, "appid": ID}.items()}
        with self.assertRaisesRegex(main.RpcFailure, "shortcut_(ownership|unconfirmed)"):
            await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same", foreign)
        owned = {key.lower(): value for key, value in self.owned(plan).items()}
        owned["appid"] = ID + 1
        with self.assertRaisesRegex(main.RpcFailure, "shortcut_(ownership|unconfirmed)"):
            await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same", owned)
        with self.assertRaises(ValueError):
            await self.plugin.shortcut("../etc", PROFILE, APP, "Same")

    async def test_artwork_readback_idempotence_preserves_override(self):
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        self.write(self.foreign, self.owned(plan))
        await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")

        async def rust(*args):
            import base64
            color, known = args[-2:]
            next_revision = f"version-1:{color}"
            result = {"revision": next_revision}
            if known != next_revision:
                result["png"] = base64.b64encode(color.encode()).decode()
            return result

        self.plugin._rust = rust
        role = "steam.grid.vertical"
        path = self.config / "grid" / f"{ID}p.png"
        self.assertIsNotNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, False))
        path.write_bytes(b"muted")
        self.assertIsNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, False))
        self.assertIsNotNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, True))
        path.write_bytes(b"color")
        self.assertIsNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, True))
        path.write_bytes(b"user custom image")
        self.assertIsNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, False))
        self.assertEqual(path.read_bytes(), b"user custom image")


    async def test_uninstall_persists_grid_intent_and_uses_owned_cache_offline(self):
        import base64
        plan = await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        self.write(self.foreign, self.owned(plan))
        await self.plugin.shortcut(ACCOUNT, PROFILE, APP, "Same")
        role = "steam.grid.vertical"
        path = self.config / "grid" / f"{ID}p.png"
        original = b"owned color"
        path.write_bytes(original)
        ledger, _, binding = self.plugin._binding(ACCOUNT, PROFILE, APP)
        binding["artwork"][role] = {"revision": "fixture:false:png1",
                                    "digest": hashlib.sha256(original).hexdigest()}
        self.plugin._save(ledger)

        async def rust(*args, image=None):
            if args[:2] == ("decky", "uninstall"):
                self.assertTrue((await self.plugin.grid_states(ACCOUNT))[0]["pending"])
                return {"removed": True}
            if args == ("decky", "mute-grid"):
                self.assertEqual(image, original)
                return {"png": base64.b64encode(b"muted").decode()}
            raise main.RpcFailure("server_unavailable")

        self.plugin._rust = rust
        snapshot = self.path.read_bytes()
        self.assertTrue((await self.plugin.uninstall(PROFILE, APP, "0" * 64))["removed"])
        self.assertEqual(await self.plugin.binding(ACCOUNT, PROFILE, APP), ID)
        self.assertEqual(self.path.read_bytes(), snapshot)
        result = await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, False)
        self.assertEqual(result["revision"], "fixture:true:png1")
        path.write_bytes(b"muted")
        self.assertIsNone(await self.plugin.artwork(ACCOUNT, PROFILE, APP, role, False))
        with self.assertRaises(main.RpcFailure):
            await self.plugin.artwork(ACCOUNT, PROFILE, APP, "steam.grid.horizontal", False)
        self.assertTrue((await self.plugin.grid_states(ACCOUNT))[0]["pending"])
        await self.plugin.finish_grids(ACCOUNT, PROFILE, APP)
        self.assertFalse((await self.plugin.grid_states(ACCOUNT))[0]["pending"])


def archive(version, unsafe=None):
    memory = io.BytesIO()
    with ZipFile(memory, "w") as result:
        for name in installer.EXPECTED:
            data = b"fixture"
            if name == "plugin.json":
                data = json.dumps({"api_version": 1, "name": "App Depot", "author": "App Depot", "flags": []}).encode()
            elif name == "package.json":
                data = json.dumps({"name": "app-depot-decky", "version": version}).encode()
            elif name == "bin/app-depot":
                data = b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00"
            info = ZipInfo("AppDepot/" + name)
            info.external_attr = (stat.S_IFREG | 0o644) << 16
            result.writestr(info, data)
        if unsafe:
            result.writestr(unsafe, b"escape")
    return memory.getvalue()


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.plugins = self.root / "plugins"
        self.plugins.mkdir(mode=0o755)

    def install(self, version, hook=lambda: None, unsafe=None):
        data = archive(version, unsafe)
        installer.install(self.plugins, data, hashlib.sha256(data).hexdigest(), version, hook)

    def test_first_repeat_update_and_activation_rollback(self):
        private = self.root / "private-installed-data"
        private.write_bytes(b"immutable test data")
        self.install("one")
        manifest = self.plugins / "AppDepot/package.json"
        inode = manifest.stat().st_ino
        self.install("one")
        self.assertEqual(manifest.stat().st_ino, inode)
        self.install("two")
        self.assertEqual(json.loads(manifest.read_bytes())["version"], "two")

        def fail():
            raise RuntimeError("activation failed")

        with self.assertRaisesRegex(RuntimeError, "activation"):
            self.install("three", fail)
        self.assertEqual(json.loads(manifest.read_bytes())["version"], "two")
        self.assertEqual(private.read_bytes(), b"immutable test data")

    def test_unsafe_paths_checksums_and_missing_decky(self):
        with self.assertRaisesRegex(ValueError, "unsafe"):
            self.install("one", unsafe="AppDepot/../../escaped")
        with self.assertRaisesRegex(ValueError, "checksum"):
            installer.install(self.plugins, archive("one"), "0" * 64, "one", lambda: None)
        self.assertFalse((self.plugins / "AppDepot").exists())
        with self.assertRaisesRegex(ValueError, "Decky Loader"):
            installer.root_for(self.root, "/usr/bin/true")

    def test_loopback_download_missing_and_interrupted_package(self):
        payload = archive("one")
        digest = hashlib.sha256(payload).hexdigest()

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == "/missing.zip":
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload if self.path == "/one.zip" else payload[:20])

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                url = f"http://127.0.0.1:{server.server_port}"
                self.assertEqual(installer.get_package(url + "/one.zip", digest, True), payload)
                with self.assertRaisesRegex(ValueError, "checksum"):
                    installer.get_package(url + "/one.zip", "0" * 64, True)
                with self.assertRaises(HTTPError):
                    installer.get_package(url + "/missing.zip", digest, True)
                with patch.object(installer.time, "sleep"):
                    with self.assertRaisesRegex(ValueError, "interrupted"):
                        installer.get_package(url + "/truncated.zip", digest, True)
                with self.assertRaises(ValueError):
                    installer.get_package(url + "/one.zip", digest, False)
            finally:
                server.shutdown()
                thread.join()
    def test_download_resume_stall_restart_and_invalid_representation(self):
        payload = archive("one") * 128
        digest = hashlib.sha256(payload).hexdigest()
        cut = 32191
        calls = {}
        etag = '"fixture"'

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                observed = calls.setdefault(self.path, [])
                observed.append((self.headers.get("Range"), self.headers.get("If-Range")))
                first = len(observed) == 1
                if self.path == "/expired-range.zip" and len(observed) == 2:
                    self.send_error(416)
                    return
                resume = not first and self.path not in ("/restart.zip", "/weak.zip", "/expired-range.zip")
                self.send_response(206 if resume else 200)
                validator = (
                    'W/"fixture"' if self.path == "/weak.zip"
                    else '"different"' if not first and self.path in ("/restart.zip", "/validator.zip")
                    else etag
                )
                self.send_header("ETag", validator)
                self.send_header("Content-Length", str(len(payload) - cut if resume else len(payload)))
                if resume:
                    start = cut - 1 if self.path == "/offset.zip" else cut
                    self.send_header("Content-Range", f"bytes {start}-{len(payload) - 1}/{len(payload)}")
                self.end_headers()
                if self.path == "/slow.zip":
                    for start in range(0, len(payload), 8192):
                        self.wfile.write(payload[start:start + 8192])
                        self.wfile.flush()
                        threading.Event().wait(0.025)
                elif first:
                    self.wfile.write(payload[:cut])
                    self.wfile.flush()
                    if self.path == "/stall.zip":
                        threading.Event().wait(0.35)
                else:
                    body = payload[cut:] if resume else payload
                    if self.path == "/corrupt.zip":
                        body = b"X" + body[1:]
                    self.wfile.write(body)

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                url = f"http://127.0.0.1:{server.server_port}"
                with patch.object(installer, "CONNECT_TIMEOUT", 0.2), patch.object(
                    installer, "IDLE_TIMEOUT", 0.2,
                ), patch.object(installer.time, "sleep"):
                    for name in ("slow", "resume", "stall", "restart", "weak", "expired-range"):
                        with self.subTest(name=name):
                            progress = []
                            self.assertEqual(
                                installer.get_package(url + f"/{name}.zip", digest, True,
                                                      progress=lambda *args: progress.append(args)), payload,
                            )
                            self.assertEqual(progress[-1][:2], (len(payload), len(payload)))
                            self.assertGreater(progress[-1][2], 0)
                    self.assertEqual(calls["/slow.zip"], [(None, None)])
                    self.assertEqual(calls["/weak.zip"], [(None, None), (None, None)])
                    self.assertEqual(calls["/expired-range.zip"], [(None, None), (f"bytes={cut}-", etag), (None, None)])
                    for name in ("resume", "stall", "restart"):
                        self.assertEqual(calls[f"/{name}.zip"], [(None, None), (f"bytes={cut}-", etag)])
                    for name in ("offset", "validator", "corrupt"):
                        message = "checksum" if name == "corrupt" else "resumed"
                        with self.subTest(name=name), self.assertRaisesRegex(ValueError, message):
                            installer.get_package(url + f"/{name}.zip", digest, True)
            finally:
                server.shutdown()
                thread.join()

    def test_release_redirect_requires_exact_https_hosts_and_strips_headers(self):
        initial = ("https://github.com/viktorliho/app-depot-client/releases/download/"
                   "decky-v0.1.0-beta.1/AppDepot-Decky-v0.1.0-beta.1-x86_64.zip")
        target = "https://release-assets.githubusercontent.com/github-production-release-asset/fixture"
        redirect = installer.ReleaseRedirect(initial)
        request = Request(initial, headers={"Authorization": "Bearer fixture", "Range": "bytes=20-", "If-Range": '"fixture"'})
        response = redirect.redirect_request(request, None, 302, "", {}, target)
        self.assertEqual(response.full_url, target)
        self.assertIsNone(response.get_header("Authorization"))
        self.assertEqual(response.get_header("Range"), "bytes=20-")
        self.assertEqual(response.get_header("If-range"), '"fixture"')
        self.assertIsNone(redirect.redirect_request(response, None, 302, "", {}, target))
        for changed in (target.replace("https:", "http:"), target.replace(".com/", ".com.evil/"),
                        target.replace(".com/", ".com:8443/"), target.replace(".com/", ".com@evil/")):
            self.assertIsNone(redirect.redirect_request(request, None, 302, "", {}, changed))

    def test_offline_bootstrap_and_persistent_failure(self):
        with tempfile.TemporaryDirectory(prefix="installer test ") as tmp:
            directory = Path(tmp)
            name = "AppDepot-Decky-Installer-v0.1.0-beta.8.py"
            script = directory / name
            script.write_text("print(development_directory)")
            entry = package.desktop_entry(name, hashlib.sha256(script.read_bytes()).hexdigest(), True)
            line = next(row for row in entry.splitlines() if row.startswith("Exec="))
            args = shlex.split(line[5:])
            desktop = directory / "Installer.desktop"
            args[args.index("%k")] = desktop.as_uri()
            env = {**os.environ, "HOME": tmp}
            result = subprocess.run(args, env=env, capture_output=True, text=True, check=True)
            self.assertEqual(result.stdout.strip(), tmp)
            script.write_text("raise AssertionError('unverified code executed')")
            failed = subprocess.run(args, env=env, capture_output=True, text=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("SHA-256 verification failed", (directory / "AppDepot-Decky-Installer.log").read_text())

    def test_compact_bootstrap_verifies_script_before_execution(self):
        script = b"print('installer fixture executed')"
        digest = hashlib.sha256(script).hexdigest()
        version = "0.1.0-beta.8"
        name = f"AppDepot-Decky-Installer-v{version}.py"
        url = f"{package.RELEASE_BASE}/decky-v{version}/{name}"
        desktop = package.desktop_entry(url, digest, False)
        line = next(line for line in desktop.splitlines() if line.startswith("Exec="))
        self.assertLess(len(line.encode()), 1024)
        self.assertLess(len(desktop.encode()), 1400)
        executable, isolated, command_flag, command, pinned_url, pinned_digest = shlex.split(line[5:])
        self.assertEqual((executable, isolated, command_flag), ("/usr/bin/python3", "-I", "-c"))
        self.assertEqual((pinned_url, pinned_digest), (url, digest))

        for invalid in (url.replace("https:", "http:"), url + "?mutable=1",
                        url.replace("github.com", "github.com.example"),
                        url.replace(f"decky-v{version}", "decky-v0.1.0-beta.7")):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                package.desktop_entry(invalid, digest, False)

        output = io.StringIO()

        def run(payload):
            with patch.object(sys, "argv", ["-c", url, digest]), patch("sys.stdout", output), \
                    patch("urllib.request.build_opener") as build_opener:
                opener = build_opener.return_value
                opener.open.side_effect = payload if isinstance(payload, Exception) else None
                opener.open.return_value = io.BytesIO(payload if isinstance(payload, bytes) else b"")
                try:
                    exec(command, {})
                finally:
                    opener.open.assert_called_once_with(url, timeout=20)
                redirect = build_opener.call_args.args[1].redirect_request
                cdn = "https://release-assets.githubusercontent.com/github-production-release-asset/fixture?token=fixture"
                target = redirect(Request(url), None, 302, "", {}, cdn)
                self.assertEqual(target.full_url, cdn)
                for invalid in (cdn.replace("https:", "http:"), cdn.replace(".com/", ".com.evil/"),
                                cdn.replace(".com/", ".com:443/"), cdn + "#fragment", url):
                    self.assertIsNone(redirect(Request(url), None, 302, "", {}, invalid))
                self.assertIsNone(redirect(target, None, 302, "", {}, cdn))

        for payload in (script + b" ", b"", b"x" * (package.SCRIPT_LIMIT + 1)):
            with self.subTest(size=len(payload)), self.assertRaisesRegex(SystemExit, "SHA-256"):
                run(payload)
        with self.assertRaises(HTTPError):
            run(HTTPError(url, 404, "Missing", {}, None))
        self.assertNotIn("installer fixture executed", output.getvalue())
        run(script)
        self.assertIn("installer fixture executed", output.getvalue())
