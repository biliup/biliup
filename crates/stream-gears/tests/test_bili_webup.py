"""Unit tests for legacy ``biliup.plugins.bili_webup`` upload & auth logic.

Self-contained for minimal CI environments (such as ``smoke-venv``) where third-party
``requests`` / ``aiohttp`` / ``rsa`` packages are not installed.
"""

import asyncio
import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import MagicMock, patch

BILI_WEBUP_PATH = (
    Path(__file__).resolve().parents[1] / "biliup" / "plugins" / "bili_webup.py"
)


class _StubCookieJar(dict):
    def set(self, name, value):
        self[name] = value

    def get_dict(self):
        return dict(self)


def _build_dependency_stubs():
    requests_mod = types.ModuleType("requests")
    requests_utils = types.ModuleType("requests.utils")
    requests_adapters = types.ModuleType("requests.adapters")
    aiohttp_mod = types.ModuleType("aiohttp")

    class RequestException(Exception):
        pass

    class ConnectionError(RequestException):
        pass

    class HTTPAdapter:
        def __init__(self, *args, **kwargs):
            pass

    class Retry:
        def __init__(self, *args, **kwargs):
            pass

    class Session:
        def __init__(self):
            self.cookies = _StubCookieJar()
            self.headers = {}

        def mount(self, *_args, **_kwargs):
            return None

        def close(self):
            return None

    def add_dict_to_cookiejar(cj, cookie_dict):
        if cookie_dict:
            cj.update(cookie_dict)
        return cj

    requests_utils.add_dict_to_cookiejar = add_dict_to_cookiejar
    requests_adapters.HTTPAdapter = HTTPAdapter
    requests_adapters.Retry = Retry

    requests_mod.RequestException = RequestException
    requests_mod.ConnectionError = ConnectionError
    requests_mod.Session = Session
    requests_mod.utils = requests_utils
    requests_mod.adapters = requests_adapters

    class ClientError(Exception):
        pass

    class ClientSession:
        async def __aenter__(self):
            return self

        async def __aexit__(self, exc_type, exc, tb):
            return False

    aiohttp_mod.ClientError = ClientError
    aiohttp_mod.ClientSession = ClientSession

    return {
        "aiohttp": aiohttp_mod,
        "requests": requests_mod,
        "requests.utils": requests_utils,
        "requests.adapters": requests_adapters,
    }


def _load_bili_webup():
    stubs = _build_dependency_stubs()
    saved = {}
    missing = object()
    for name in (*stubs.keys(), "rsa"):
        saved[name] = sys.modules.get(name, missing)
    try:
        for name, mod in stubs.items():
            if sys.modules.get(name) is None:
                sys.modules[name] = mod
        spec = importlib.util.spec_from_file_location(
            "_bili_webup_under_test", BILI_WEBUP_PATH
        )
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for name, previous in saved.items():
            if previous is missing:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = previous


bili_webup = _load_bili_webup()


class _FakeResponse:
    def __init__(self, payload=None, status_code=200):
        self._payload = payload if payload is not None else {}
        self.status_code = status_code

    def json(self):
        return self._payload


class BiliWebupSecurityAndUploadTests(unittest.TestCase):
    def _client_and_session(self, module=bili_webup):
        bili = module.BiliBili(module.Data())
        session = MagicMock()
        session.cookies = _StubCookieJar()
        bili._BiliBili__session = session
        return bili, session

    def test_loads_without_requests_or_aiohttp_and_restores_sys_modules(self):
        tracked = ("aiohttp", "requests", "requests.utils", "requests.adapters", "rsa")
        missing = object()
        original = {k: sys.modules.get(k, missing) for k in tracked}
        try:
            for k in tracked:
                sys.modules[k] = None
            isolated = _load_bili_webup()
            for k in tracked:
                self.assertIsNone(sys.modules[k])
        finally:
            for k, prev in original.items():
                if prev is missing:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = prev

        bili, session = self._client_and_session(isolated)
        session.get.return_value = _FakeResponse(
            {
                "lines": [
                    {"os": "upos", "query": "upcdn=err", "probe_url": "//bad/OK"},
                    {"os": "upos", "query": "upcdn=ok", "probe_url": "//good/OK"},
                ],
                "probe": {"get": 1},
            }
        )
        conn_err = isolated.requests.ConnectionError("offline")
        session.request.side_effect = [conn_err, _FakeResponse({}, status_code=200)]
        self.assertEqual(bili.probe()["query"], "upcdn=ok")

    def test_auth_and_submission_urls_always_use_https(self):
        source = BILI_WEBUP_PATH.read_text(encoding="utf-8")
        self.assertNotIn("http://passport.bilibili.com", source)
        self.assertNotIn("http://api.bilibili.com", source)
        self.assertNotIn("http://member.bilibili.com", source)

        bili, session = self._client_and_session()
        session.post.return_value = _FakeResponse({"code": 0, "data": {"url": "ok"}})
        bili.get_qrcode()
        qrcode_url = session.post.call_args[0][0]
        self.assertTrue(qrcode_url.startswith("https://passport.bilibili.com/"))

        session.get.return_value = _FakeResponse({"code": 0, "data": {"mid": 1}})
        bili.myinfo({"SESSDATA": "x"})
        myinfo_url = session.get.call_args[0][0]
        self.assertEqual(myinfo_url, "https://api.bilibili.com/x/space/myinfo")
        self.assertEqual(session.cookies.get("SESSDATA"), "x")

        bili.access_token = "tok"
        bili.video.videos = [{"title": "p1", "filename": "f", "desc": ""}]
        bili.video.title = "title"
        session.post.return_value = _FakeResponse({"code": 0, "data": {"aid": 1}})
        bili.submit_client()
        submit_url = session.post.call_args[0][0]
        self.assertTrue(submit_url.startswith("https://member.bilibili.com/"))

    def test_login_by_qrcode_raises_timeout_error_instead_of_string(self):
        bili, session = self._client_and_session()
        session.post.return_value = _FakeResponse({"code": 86039})

        async def _fast_sleep(_delay):
            return None

        with patch.object(bili_webup.asyncio, "sleep", side_effect=_fast_sleep):
            with self.assertRaises(TimeoutError) as ctx:
                asyncio.run(bili.login_by_qrcode({"data": {"auth_code": "abc"}}))
        self.assertIn("Qrcode timeout", str(ctx.exception))

    def test_probe_skips_non_200_and_network_errors_to_pick_healthy_line(self):
        bili, session = self._client_and_session()
        lines = [
            {"os": "upos", "query": "upcdn=bad502", "probe_url": "//bad1.example/OK"},
            {"os": "upos", "query": "upcdn=err", "probe_url": "//bad2.example/OK"},
            {"os": "upos", "query": "upcdn=good", "probe_url": "//good.example/OK"},
        ]
        session.get.return_value = _FakeResponse({"lines": lines, "probe": {"get": 1}})

        def _probe_request(_method, url, **_kwargs):
            if "bad1.example" in url:
                return _FakeResponse({}, status_code=502)
            if "bad2.example" in url:
                raise bili_webup.requests.ConnectionError("connection reset")
            return _FakeResponse({}, status_code=200)

        session.request.side_effect = _probe_request
        chosen = bili.probe()
        self.assertIsNotNone(chosen)
        self.assertEqual(chosen["query"], "upcdn=good")
        self.assertIn("cost", chosen)

        session.request.side_effect = lambda *_a, **_kw: _FakeResponse({}, status_code=503)
        with self.assertRaises(RuntimeError):
            bili.probe()

    def test_upos_sorts_out_of_order_parts_by_part_number_before_merge(self):
        bili, session = self._client_and_session()
        merged_payloads = []

        def _post(url, **kwargs):
            if url.endswith("?uploads&output=json"):
                return _FakeResponse({"upload_id": "up-123"})
            merged_payloads.append(kwargs["json"])
            return _FakeResponse({"OK": 1})

        session.post.side_effect = _post

        class _FakePutCtx:
            def __init__(self, part_number, gate):
                self._part_number = part_number
                self._gate = gate

            async def __aenter__(self):
                # Force part 1 to finish AFTER parts 2 and 3 so append order is scrambled.
                if self._part_number == 1:
                    await self._gate.wait()
                elif self._part_number == 3:
                    self._gate.set()
                return self

            async def __aexit__(self, exc_type, exc, tb):
                return False

        gate = asyncio.Event()

        class _FakeClientSession:
            async def __aenter__(self):
                return self

            async def __aexit__(self, exc_type, exc, tb):
                return False

            def put(self, _url, params=None, **_kwargs):
                return _FakePutCtx(params["partNumber"], gate)

        async def _run_upload():
            nonlocal gate
            gate = asyncio.Event()
            raw = io.BytesIO(b"aaaa" + b"bbbb" + b"cc")
            raw.name = "clip.mp4"
            ret = {
                "chunk_size": 4,
                "auth": "auth-token",
                "endpoint": "//upos-cs-upcdnbldsa.bilivideo.com",
                "biz_id": 99,
                "upos_uri": "upos://ugcupos/remote_key.mp4",
            }
            with patch.object(bili_webup.aiohttp, "ClientSession", _FakeClientSession):
                return await bili.upos(raw, 10, ret, tasks=3)

        result = asyncio.run(_run_upload())
        self.assertEqual(result["filename"], "remote_key")
        self.assertEqual(len(merged_payloads), 1)
        self.assertEqual(
            merged_payloads[0]["parts"],
            [
                {"partNumber": 1, "eTag": "etag"},
                {"partNumber": 2, "eTag": "etag"},
                {"partNumber": 3, "eTag": "etag"},
            ],
        )

    def test_password_login_persists_token_info_and_cookie_info_schema(self):
        bili, session = self._client_and_session()
        fake_rsa = types.SimpleNamespace(
            encrypt=lambda data, _pub: b"enc:" + data,
            PublicKey=types.SimpleNamespace(load_pkcs1_openssl_pem=lambda pem: pem),
        )
        session.get.side_effect = [
            _FakeResponse({"code": 0, "data": {"hash": "salt_", "key": "PEM"}}),
            _FakeResponse({"code": 0, "data": {"isLogin": True}}),
        ]
        session.post.return_value = _FakeResponse(
            {
                "code": 0,
                "data": {
                    "sso": ["https://passport.bilibili.com"],
                    "cookie_info": {
                        "cookies": [
                            {"name": "SESSDATA", "value": "sess-val"},
                            {"name": "bili_jct", "value": "csrf-val"},
                        ]
                    },
                    "token_info": {
                        "mid": 42,
                        "access_token": "acc-token",
                        "refresh_token": "ref-token",
                        "expires_in": 7200,
                    },
                },
            }
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            cookie_file = Path(tmpdir) / "cookies.json"
            bili.persistence_path = str(cookie_file)
            with patch.object(bili_webup, "rsa", fake_rsa):
                bili.login_by_password("alice", "pw")
            bili.store()

            persisted = json.loads(cookie_file.read_text(encoding="utf-8"))
            self.assertEqual(persisted["token_info"]["access_token"], "acc-token")
            self.assertEqual(persisted["token_info"]["refresh_token"], "ref-token")
            self.assertEqual(
                persisted["cookie_info"]["cookies"],
                [
                    {"name": "SESSDATA", "value": "sess-val"},
                    {"name": "bili_jct", "value": "csrf-val"},
                ],
            )

            # Verify reload + login_by_cookies succeeds without KeyError:
            reloaded, reloaded_session = self._client_and_session()
            reloaded_session.get.return_value = _FakeResponse({"code": 0})
            reloaded.persistence_path = str(cookie_file)
            reloaded.load()
            self.assertEqual(reloaded.access_token, "acc-token")
            self.assertEqual(reloaded.refresh_token, "ref-token")
            reloaded.login_by_cookies(reloaded.cookies)
            self.assertEqual(reloaded_session.cookies.get("SESSDATA"), "sess-val")
            self.assertEqual(reloaded._BiliBili__bili_jct, "csrf-val")


if __name__ == "__main__":
    unittest.main()
