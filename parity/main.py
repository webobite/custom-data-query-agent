"""Stand-in for mcp-server-python/main.py that runs the Rust services.

The parity check copies the Python test files, unchanged, next to this module
and runs them. Their `import main` finds this file, so every request they make
goes to the Rust gateway instead of the FastAPI app.

`PARITY_MODE=split` (default) starts `cdq-query` and `cdq-gateway` as separate
processes. `PARITY_MODE=allinone` starts `cdq-allinone`. The binaries come from
`CDQ_BIN_DIR` (default `target/debug`).

The tests change `API_KEY` and `DATA_FILE_PATH` between cases, so each time a
test client starts (the app's lifespan), the services are restarted if those
settings changed.

One test replaces `main.run_query` with a function that raises, to check that
errors never leak. Here that function is called before each `/query`, and if
it raises, the request is sent with a header that makes the gateway fail on
purpose (allowed only because the gateway is started with
`CDQ_ENABLE_TEST_FAULTS=true`). The gateway's own panic handler then answers.
"""

from __future__ import annotations

import atexit
import contextlib
import os
import secrets
import socket
import subprocess
import time
from pathlib import Path

import httpx
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import Response
from starlette.routing import Route

REPO = Path(__file__).resolve().parents[1]
DEFAULT_DATA_FILE = REPO / "mcp-server-python" / "data" / "sample_data.csv"
BIN_DIR = Path(os.getenv("CDQ_BIN_DIR", str(REPO / "target" / "debug")))
MODE = os.getenv("PARITY_MODE", "split")
HOP_HEADERS = {"host", "content-length", "transfer-encoding", "connection"}


def run_query(*_args, **_kwargs):
    """Replaced by the error-leak test. Does nothing otherwise."""
    return None


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class _Services:
    def __init__(self) -> None:
        self.config: tuple | None = None
        self.procs: list[subprocess.Popen] = []
        self.base_url = ""

    def ensure(self) -> None:
        config = (os.getenv("API_KEY") or None, os.getenv("DATA_FILE_PATH", str(DEFAULT_DATA_FILE)))
        if config == self.config and all(p.poll() is None for p in self.procs):
            return
        self.stop()
        api_key, data_file = config
        port = _free_port()
        env = {
            k: v
            for k, v in os.environ.items()
            if k not in {"API_KEY", "DATABASE_URL", "NATS_URL", "CATALOG_GRPC_URL"}
        }
        env.update(
            {
                "BIND_ADDR": "127.0.0.1",
                "PORT": str(port),
                "DATA_FILE_PATH": data_file,
                "CDQ_ENABLE_TEST_FAULTS": "true",
                "RATE_LIMIT_PER_MINUTE": "100000",
                "RATE_LIMIT_BURST": "100000",
                "LOG_LEVEL": os.getenv("LOG_LEVEL", "warn"),
            }
        )
        if api_key:
            env["API_KEY"] = api_key
        if MODE == "allinone":
            self.procs.append(subprocess.Popen([str(BIN_DIR / "cdq-allinone")], env=env))
        elif MODE == "split":
            grpc_port = _free_port()
            env["INTERNAL_TOKEN_SECRET"] = secrets.token_hex(32)
            env["QUERY_GRPC_ADDR"] = f"127.0.0.1:{grpc_port}"
            env["QUERY_GRPC_URL"] = f"http://127.0.0.1:{grpc_port}"
            self.procs.append(subprocess.Popen([str(BIN_DIR / "cdq-query")], env=env))
            self.procs.append(subprocess.Popen([str(BIN_DIR / "cdq-gateway")], env=env))
        else:
            raise RuntimeError(f"unknown PARITY_MODE {MODE!r}; use split or allinone")
        self.base_url = f"http://127.0.0.1:{port}"
        self.config = config
        self._wait(expect_data=Path(data_file).is_file())

    def _wait(self, expect_data: bool) -> None:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if any(p.poll() is not None for p in self.procs):
                raise RuntimeError("a Rust service exited during startup")
            with contextlib.suppress(httpx.HTTPError):
                status = httpx.get(f"{self.base_url}/health", timeout=1).status_code
                if status == 200 or (status == 503 and not expect_data):
                    return
            time.sleep(0.1)
        raise RuntimeError("the Rust services did not become ready within 30 seconds")

    def stop(self) -> None:
        for p in self.procs:
            p.terminate()
        for p in self.procs:
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()
        self.procs = []
        self.config = None


_services = _Services()
atexit.register(_services.stop)


@contextlib.asynccontextmanager
async def _lifespan(_app):
    _services.ensure()
    async with httpx.AsyncClient(base_url=_services.base_url, timeout=30) as client:
        _app.state.client = client
        yield


async def _proxy(request: Request) -> Response:
    headers = {k: v for k, v in request.headers.items() if k.lower() not in HOP_HEADERS}
    if request.url.path == "/query" and request.method == "POST":
        try:
            run_query()
        except Exception:  # noqa: BLE001 - the test's stand-in raises on purpose
            headers["x-cdq-test-fault"] = "panic"
    upstream = await request.app.state.client.request(
        request.method,
        request.url.path,
        params=request.query_params,
        headers=headers,
        content=await request.body(),
    )
    out = {k: v for k, v in upstream.headers.items() if k.lower() not in HOP_HEADERS}
    return Response(upstream.content, status_code=upstream.status_code, headers=out)


METHODS = ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "HEAD"]
app = Starlette(
    routes=[
        Route("/", _proxy, methods=METHODS),
        Route("/{path:path}", _proxy, methods=METHODS),
    ],
    lifespan=_lifespan,
)
