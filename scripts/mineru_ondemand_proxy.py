#!/usr/bin/env python3
"""On-demand reverse proxy for self-hosted MinerU 4.x (`mineru-kit api-server`).

Designed for low-RAM Apple Silicon servers (e.g. 16 GB Mac mini) running LLM Wiki
24x7. Keeps RAM usage near ~15 MB while idle, answers health/tier probes without
waking MinerU, starts `mineru-kit api-server` with low-memory MPS/VLM limits on
the first real parsing request, and tears down the entire backend process group
after an idle timeout so unified memory is returned to macOS immediately.

Zero third-party dependencies — runs on macOS system Python 3.9+.
"""

from __future__ import annotations

import argparse
import errno
import http.client
import json
import os
import shlex
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Dict, List, Optional, Tuple
from urllib.parse import urlsplit

TIER_ORDER = ("flash", "basic", "standard", "advanced")

HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
    }
)

STANDBY_PROBE_PATHS = frozenset({"/health", "/v1/health", "/v1/tiers", "/v1/models"})
STREAM_CHUNK_SIZE = 64 * 1024


def log(msg: str) -> None:
    ts = time.strftime("%Y-%m-%d %H:%M:%S")
    print(f"[{ts}] [mineru-ondemand] {msg}", flush=True)


def advertised_tiers(max_tier: str) -> List[str]:
    norm = (max_tier or "advanced").strip().lower()
    if norm == "auto":
        return list(TIER_ORDER)
    if norm in TIER_ORDER:
        idx = TIER_ORDER.index(norm)
        return list(TIER_ORDER[: idx + 1])
    return list(TIER_ORDER)


class BackendManager:
    """Manages the lifecycle of the on-demand `mineru-kit api-server` process."""

    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self._lock = threading.Lock()
        self._proc: Optional[subprocess.Popen[bytes]] = None
        self._active_requests = 0
        self._last_work_at = 0.0
        self._shutting_down = False
        self._reaper_stop = threading.Event()
        self._reaper_thread = threading.Thread(
            target=self._idle_reaper_loop,
            name="mineru-idle-reaper",
            daemon=True,
        )
        self._reaper_thread.start()

    def _build_command(self) -> Tuple[List[str], Dict[str, str]]:
        env = os.environ.copy()
        if self.args.mps_high_watermark is not None:
            env["PYTORCH_MPS_HIGH_WATERMARK_RATIO"] = str(self.args.mps_high_watermark)
        if self.args.mps_low_watermark is not None:
            env["PYTORCH_MPS_LOW_WATERMARK_RATIO"] = str(self.args.mps_low_watermark)

        if self.args.backend_cmd:
            cmd = shlex.split(self.args.backend_cmd)
            return cmd, env

        cmd = [
            os.path.expanduser(self.args.mineru_bin),
            "api-server",
            "--host",
            self.args.backend_host,
            "--port",
            str(self.args.backend_port),
            "--tier",
            self.args.tier,
            "--concurrency",
            str(self.args.concurrency),
            "--vlm-max-concurrency",
            str(self.args.vlm_max_concurrency),
            "--retention-seconds",
            str(self.args.retention_seconds),
        ]
        if self.args.upload_dir:
            cmd.extend(["--upload-dir", os.path.expanduser(self.args.upload_dir)])
        if self.args.api_key:
            cmd.extend(["--api-key", self.args.api_key])
        if self.args.disable_image_analysis:
            cmd.append("--disable-image-analysis")
        if self.args.extra_arg:
            for raw in self.args.extra_arg:
                cmd.extend(shlex.split(raw))
        return cmd, env

    def is_running(self) -> bool:
        with self._lock:
            return self._is_running_locked()

    def _is_running_locked(self) -> bool:
        if self._proc is None:
            return False
        if self._proc.poll() is not None:
            self._proc = None
            return False
        return True

    def _probe_backend_ready(self) -> bool:
        headers: Dict[str, str] = {}
        if self.args.api_key:
            headers["Authorization"] = f"Bearer {self.args.api_key}"
        for probe_path in ("/v1/tiers", "/v1/health", "/health"):
            conn: Optional[http.client.HTTPConnection] = None
            try:
                conn = http.client.HTTPConnection(
                    self.args.backend_host,
                    self.args.backend_port,
                    timeout=2.0,
                )
                conn.request("GET", probe_path, headers=headers)
                resp = conn.getresponse()
                resp.read()
                if 200 <= resp.status < 500 and resp.status != 404:
                    return True
            except OSError:
                return False
            except http.client.HTTPException:
                return False
            finally:
                if conn is not None:
                    try:
                        conn.close()
                    except Exception:
                        pass
        return False

    def acquire_backend(self, counts_as_work: bool) -> None:
        with self._lock:
            if self._shutting_down:
                raise RuntimeError("Proxy is shutting down")
            if self._is_running_locked():
                self._active_requests += 1
                if counts_as_work:
                    self._last_work_at = time.monotonic()
                return

            cmd, env = self._build_command()
            log(f"Starting MinerU backend: {' '.join(cmd)}")
            try:
                proc = subprocess.Popen(
                    cmd,
                    env=env,
                    start_new_session=True,
                )
            except OSError as exc:
                raise RuntimeError(f"Failed to launch MinerU backend ({cmd[0]}): {exc}") from exc
            self._proc = proc
            self._last_work_at = time.monotonic()

            deadline = time.monotonic() + self.args.startup_timeout
            while time.monotonic() < deadline:
                if self._shutting_down:
                    self._stop_locked(reason="proxy shutdown during startup")
                    raise RuntimeError("Proxy is shutting down")
                exit_code = proc.poll()
                if exit_code is not None:
                    self._proc = None
                    raise RuntimeError(
                        f"MinerU backend exited prematurely during startup (code {exit_code})"
                    )
                if self._probe_backend_ready():
                    self._active_requests += 1
                    self._last_work_at = time.monotonic()
                    log(
                        f"MinerU backend ready on {self.args.backend_host}:{self.args.backend_port} "
                        f"(pid={proc.pid})"
                    )
                    return
                time.sleep(0.25)

            self._stop_locked(reason="startup timeout")
            raise RuntimeError(
                f"MinerU backend did not become ready within {self.args.startup_timeout}s"
            )

    def end_request(self, counts_as_work: bool) -> None:
        with self._lock:
            self._active_requests = max(0, self._active_requests - 1)
            if counts_as_work:
                self._last_work_at = time.monotonic()

    def _stop_locked(self, reason: str) -> None:
        proc = self._proc
        self._proc = None
        if proc is None or proc.poll() is not None:
            return
        log(f"Stopping MinerU backend (pid={proc.pid}, reason={reason}) to free RAM")
        try:
            pgid = os.getpgid(proc.pid)
        except OSError:
            pgid = None

        try:
            if pgid is not None:
                os.killpg(pgid, signal.SIGTERM)
            else:
                proc.terminate()
        except OSError as exc:
            if exc.errno != errno.ESRCH:
                log(f"SIGTERM warning for pid={proc.pid}: {exc}")

        try:
            proc.wait(timeout=self.args.stop_grace_seconds)
            log(f"MinerU backend stopped cleanly (pid={proc.pid})")
            return
        except subprocess.TimeoutExpired:
            log(
                f"MinerU backend (pid={proc.pid}) did not exit within "
                f"{self.args.stop_grace_seconds}s; sending SIGKILL"
            )

        try:
            if pgid is not None:
                os.killpg(pgid, signal.SIGKILL)
            else:
                proc.kill()
        except OSError as exc:
            if exc.errno != errno.ESRCH:
                log(f"SIGKILL warning for pid={proc.pid}: {exc}")
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        log(f"MinerU backend force-killed (pid={proc.pid})")

    def _idle_reaper_loop(self) -> None:
        check_interval = min(5.0, max(0.5, self.args.idle_timeout / 4.0))
        while not self._reaper_stop.wait(check_interval):
            with self._lock:
                if not self._is_running_locked():
                    continue
                if self._active_requests > 0:
                    continue
                idle_for = time.monotonic() - self._last_work_at
                if idle_for >= self.args.idle_timeout:
                    self._stop_locked(reason=f"idle {int(idle_for)}s >= {int(self.args.idle_timeout)}s")

    def shutdown(self) -> None:
        self._reaper_stop.set()
        with self._lock:
            self._shutting_down = True
            self._stop_locked(reason="proxy shutdown")


def make_handler(manager: BackendManager, args: argparse.Namespace):
    expected_key = (args.api_key or "").strip()
    tier_list = advertised_tiers(args.tier)

    class OnDemandProxyHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *msg_args) -> None:
            if args.verbose:
                log(f"{self.address_string()} - {fmt % msg_args}")

        def _check_standby_auth(self) -> bool:
            if not expected_key:
                return True
            auth = (self.headers.get("Authorization") or "").strip()
            if auth == f"Bearer {expected_key}":
                return True
            x_api_key = (self.headers.get("X-API-Key") or "").strip()
            if x_api_key == expected_key:
                return True
            return False

        def _send_json(self, status: int, payload: Dict[str, object]) -> None:
            body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.close_connection = True
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def _maybe_handle_standby_probe(self, path_only: str) -> bool:
            if self.command not in ("GET", "HEAD"):
                return False
            if path_only not in STANDBY_PROBE_PATHS:
                return False
            if manager.is_running():
                return False
            if not self._check_standby_auth():
                self._send_json(401, {"detail": "Unauthorized"})
                return True
            if path_only == "/v1/tiers":
                self._send_json(
                    200,
                    {
                        "tiers": [{"name": name, "available": True} for name in tier_list],
                        "default_tier": args.tier,
                        "standby": True,
                    },
                )
                return True
            if path_only == "/v1/models":
                self._send_json(
                    200,
                    {
                        "object": "list",
                        "data": [],
                        "standby": True,
                    },
                )
                return True
            self._send_json(
                200,
                {
                    "status": "ok",
                    "standby": True,
                    "version": "mineru-ondemand-proxy",
                },
            )
            return True

        def _read_request_body_chunks(self):
            te = (self.headers.get("Transfer-Encoding") or "").lower()
            if "chunked" in te:
                while True:
                    size_line = self.rfile.readline(65536)
                    if not size_line:
                        break
                    chunk_size = int(size_line.split(b";", 1)[0].strip(), 16)
                    if chunk_size == 0:
                        while True:
                            trailer = self.rfile.readline(65536)
                            if trailer in (b"", b"\r\n", b"\n"):
                                break
                        break
                    remaining = chunk_size
                    while remaining > 0:
                        data = self.rfile.read(min(STREAM_CHUNK_SIZE, remaining))
                        if not data:
                            raise EOFError("Unexpected EOF in chunked request body")
                        remaining -= len(data)
                        yield data
                    # Trailing CRLF after chunk payload
                    self.rfile.read(2)
                return

            content_length_raw = self.headers.get("Content-Length")
            if not content_length_raw:
                return
            remaining = int(content_length_raw)
            while remaining > 0:
                data = self.rfile.read(min(STREAM_CHUNK_SIZE, remaining))
                if not data:
                    raise EOFError("Unexpected EOF in request body")
                remaining -= len(data)
                yield data

        def _proxy_request(self) -> None:
            path_only = urlsplit(self.path).path.rstrip("/") or "/"
            if self._maybe_handle_standby_probe(path_only):
                return

            counts_as_work = path_only not in STANDBY_PROBE_PATHS
            try:
                manager.acquire_backend(counts_as_work=counts_as_work)
            except Exception as exc:
                log(f"Backend startup error: {exc}")
                self._send_json(503, {"detail": str(exc)})
                return

            self.close_connection = True
            conn: Optional[http.client.HTTPConnection] = None
            try:
                conn = http.client.HTTPConnection(
                    args.backend_host,
                    args.backend_port,
                    timeout=args.proxy_timeout,
                )
                conn.putrequest(
                    self.command,
                    self.path,
                    skip_host=True,
                    skip_accept_encoding=True,
                )

                te = (self.headers.get("Transfer-Encoding") or "").lower()
                is_chunked_in = "chunked" in te
                client_host = self.headers.get("Host")
                if client_host:
                    conn.putheader("Host", client_host)
                    conn.putheader("X-Forwarded-Host", client_host)
                else:
                    conn.putheader("Host", f"{args.backend_host}:{args.backend_port}")
                conn.putheader("X-Forwarded-Proto", "http")
                conn.putheader("Connection", "close")

                for key, value in self.headers.items():
                    lower = key.lower()
                    if lower in HOP_BY_HOP_HEADERS or lower == "host":
                        continue
                    if is_chunked_in and lower == "content-length":
                        continue
                    conn.putheader(key, value)

                if is_chunked_in:
                    conn.putheader("Transfer-Encoding", "chunked")
                    conn.endheaders()
                    for chunk in self._read_request_body_chunks():
                        conn.send(f"{len(chunk):x}\r\n".encode("ascii"))
                        conn.send(chunk)
                        conn.send(b"\r\n")
                    conn.send(b"0\r\n\r\n")
                else:
                    conn.endheaders()
                    for chunk in self._read_request_body_chunks():
                        conn.send(chunk)

                resp = conn.getresponse()
                resp_headers = [
                    (k, v)
                    for k, v in resp.getheaders()
                    if k.lower() not in HOP_BY_HOP_HEADERS
                ]
                has_content_length = any(k.lower() == "content-length" for k, _ in resp_headers)
                no_body = (
                    self.command == "HEAD"
                    or resp.status in (204, 304)
                    or (100 <= resp.status < 200)
                )

                self.send_response(resp.status, resp.reason)
                for k, v in resp_headers:
                    self.send_header(k, v)
                if not no_body and not has_content_length:
                    self.send_header("Transfer-Encoding", "chunked")
                self.send_header("Connection", "close")
                self.end_headers()

                if not no_body:
                    if has_content_length:
                        while True:
                            chunk = resp.read(STREAM_CHUNK_SIZE)
                            if not chunk:
                                break
                            self.wfile.write(chunk)
                    else:
                        while True:
                            chunk = resp.read(STREAM_CHUNK_SIZE)
                            if not chunk:
                                break
                            self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                            self.wfile.write(chunk)
                            self.wfile.write(b"\r\n")
                        self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
            except BrokenPipeError:
                pass
            except Exception as exc:
                log(f"Proxy error on {self.command} {self.path}: {exc}")
                try:
                    self._send_json(502, {"detail": f"Upstream MinerU error: {exc}"})
                except Exception:
                    pass
            finally:
                if conn is not None:
                    try:
                        conn.close()
                    except Exception:
                        pass
                manager.end_request(counts_as_work=counts_as_work)

        def do_GET(self) -> None:
            self._proxy_request()

        def do_HEAD(self) -> None:
            self._proxy_request()

        def do_POST(self) -> None:
            self._proxy_request()

        def do_PUT(self) -> None:
            self._proxy_request()

        def do_DELETE(self) -> None:
            self._proxy_request()

        def do_PATCH(self) -> None:
            self._proxy_request()

        def do_OPTIONS(self) -> None:
            self._proxy_request()

    return OnDemandProxyHandler


class ReusableThreadingHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True


def parse_args(argv: Optional[List[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="On-demand idle-sleeping proxy for MinerU 4.x api-server (16 GB Mac mini friendly)."
    )
    parser.add_argument("--listen-host", default="127.0.0.1", help="Proxy listen host (use 0.0.0.0 for LAN)")
    parser.add_argument("--listen-port", type=int, default=8000, help="Proxy listen port (default: 8000)")
    parser.add_argument("--backend-host", default="127.0.0.1", help="Internal MinerU bind host (default: 127.0.0.1)")
    parser.add_argument("--backend-port", type=int, default=8001, help="Internal MinerU bind port (default: 8001)")
    parser.add_argument("--mineru-bin", default="~/.local/bin/mineru-kit", help="Path to mineru-kit executable")
    parser.add_argument("--tier", default="advanced", help="MinerU --tier upper bound (default: advanced)")
    parser.add_argument("--concurrency", type=int, default=1, help="MinerU --concurrency (default: 1)")
    parser.add_argument("--vlm-max-concurrency", type=int, default=2, help="MinerU --vlm-max-concurrency (default: 2)")
    parser.add_argument("--retention-seconds", type=int, default=600, help="MinerU --retention-seconds (default: 600)")
    parser.add_argument("--upload-dir", default=None, help="Optional MinerU --upload-dir")
    parser.add_argument("--api-key", default=None, help="Optional shared API key for both proxy standby probes and MinerU")
    parser.add_argument("--disable-image-analysis", action="store_true", help="Pass --disable-image-analysis to MinerU")
    parser.add_argument("--mps-high-watermark", type=float, default=0.5, help="PYTORCH_MPS_HIGH_WATERMARK_RATIO (default: 0.5)")
    parser.add_argument("--mps-low-watermark", type=float, default=0.3, help="PYTORCH_MPS_LOW_WATERMARK_RATIO (default: 0.3)")
    parser.add_argument("--idle-timeout", type=float, default=600.0, help="Idle seconds before stopping MinerU (default: 600)")
    parser.add_argument("--startup-timeout", type=float, default=90.0, help="Seconds to wait for MinerU HTTP startup (default: 90)")
    parser.add_argument("--stop-grace-seconds", type=float, default=15.0, help="Seconds to wait after SIGTERM before SIGKILL")
    parser.add_argument("--proxy-timeout", type=float, default=600.0, help="Per-request upstream read timeout in seconds")
    parser.add_argument("--extra-arg", action="append", default=[], help="Additional argument(s) forwarded to mineru-kit")
    parser.add_argument("--backend-cmd", default=None, help="Override full backend launch command (for custom setups/tests)")
    parser.add_argument("--verbose", action="store_true", help="Log every proxied HTTP request")
    return parser.parse_args(argv)


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)
    if args.listen_port == args.backend_port and args.listen_host in ("0.0.0.0", "::", args.backend_host):
        log("ERROR: --listen-port and --backend-port must be different")
        return 2

    manager = BackendManager(args)
    server = ReusableThreadingHTTPServer(
        (args.listen_host, args.listen_port),
        make_handler(manager, args),
    )

    shutdown_once = threading.Event()

    def handle_signal(signum: int, _frame) -> None:
        if shutdown_once.is_set():
            return
        shutdown_once.set()
        log(f"Received signal {signum}, shutting down proxy and backend...")
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    log(
        f"Listening on http://{args.listen_host}:{args.listen_port} -> "
        f"on-demand MinerU http://{args.backend_host}:{args.backend_port} "
        f"(tier={args.tier}, idle={int(args.idle_timeout)}s, "
        f"vlm_conc={args.vlm_max_concurrency}, mps={args.mps_low_watermark}/{args.mps_high_watermark})"
    )
    try:
        server.serve_forever(poll_interval=0.5)
    finally:
        server.server_close()
        manager.shutdown()
    return 0


if __name__ == "__main__":
    sys.exit(main())
