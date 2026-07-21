#!/usr/bin/env python3
"""Production-path protocol smoke for a Company OS contained Hermes turn.

This starts the real patched Hermes dashboard and crosses its WebSocket RPC
boundary. Only the final OpenAI-compatible model edge is deterministic. The
test records the exact request received there and fails if Hermes adds hidden
messages, duplicates the final user turn, exposes tools, changes the model, or
accepts a bad Company OS capability.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import websockets


ROUTE_PROVIDER = "local_openai_compat"
ROUTE_MODEL = "local/mlx-community/gemma-4-31b-it-4bit"
ENDPOINT_MODEL = "mlx-community/gemma-4-31b-it-4bit"
EXPECTED_MESSAGES = [
    {"role": "system", "content": "Company OS canonical policy"},
    {"role": "user", "content": "What changed yesterday?"},
    {"role": "assistant", "content": "The prior bounded answer."},
    {"role": "user", "content": "Give me the final concise answer."},
]
EXPECTED_ANSWER = "The final bounded answer."


class EdgeState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.chat_requests: list[dict[str, Any]] = []
        self.auth_headers: list[str] = []
        self.unexpected_paths: list[str] = []


class LocalModelHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    state: EdgeState

    def log_message(self, _format: str, *_args: object) -> None:
        return

    def _json(self, status: int, value: dict[str, Any]) -> None:
        body = json.dumps(value, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler contract
        if self.path.rstrip("/") == "/v1/models":
            self._json(
                200,
                {
                    "object": "list",
                    "data": [
                        {
                            "id": ENDPOINT_MODEL,
                            "object": "model",
                            "created": 0,
                            "owned_by": "company-os-test",
                            "context_length": 131072,
                        }
                    ],
                },
            )
            return
        if self.path.rstrip("/") in {
            "/api/v1/models",
            "/api/tags",
            "/v1/props",
            "/props",
            "/version",
        }:
            # Hermes probes several Ollama/vLLM/LM Studio metadata shapes
            # before the standard OpenAI models endpoint. A 404 is the normal
            # signal to continue discovery; these are not execution calls.
            self._json(404, {"error": {"message": "unsupported metadata shape"}})
            return
        with self.state.lock:
            self.state.unexpected_paths.append(self.path)
        self._json(404, {"error": {"message": "not found"}})

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler contract
        if self.path.rstrip("/") != "/v1/chat/completions":
            with self.state.lock:
                self.state.unexpected_paths.append(self.path)
            self._json(404, {"error": {"message": "not found"}})
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        with self.state.lock:
            self.state.chat_requests.append(body)
            self.state.auth_headers.append(self.headers.get("Authorization", ""))

        if not body.get("stream"):
            self._json(
                200,
                {
                    "id": "chatcmpl-company-os-c3",
                    "object": "chat.completion",
                    "created": int(time.time()),
                    "model": ENDPOINT_MODEL,
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": EXPECTED_ANSWER},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 31,
                        "completion_tokens": 6,
                        "total_tokens": 37,
                    },
                },
            )
            return

        chunks = [
            {
                "id": "chatcmpl-company-os-c3",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": ENDPOINT_MODEL,
                "choices": [
                    {
                        "index": 0,
                        "delta": {"role": "assistant", "content": EXPECTED_ANSWER},
                        "finish_reason": None,
                    }
                ],
            },
            {
                "id": "chatcmpl-company-os-c3",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": ENDPOINT_MODEL,
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            },
            {
                "id": "chatcmpl-company-os-c3",
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": ENDPOINT_MODEL,
                "choices": [],
                "usage": {
                    "prompt_tokens": 31,
                    "completion_tokens": 6,
                    "total_tokens": 37,
                },
            },
        ]
        frames = b"".join(
            f"data: {json.dumps(chunk, separators=(',', ':'))}\n\n".encode()
            for chunk in chunks
        ) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(frames)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(frames)


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_for_dashboard(port: int, token: str, process: subprocess.Popen[str]) -> None:
    deadline = time.monotonic() + 45
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/api/status",
        headers={"Authorization": f"Bearer {token}"},
    )
    last_error = "not ready"
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Hermes dashboard exited early with {process.returncode}")
        try:
            with urllib.request.urlopen(request, timeout=2) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, TimeoutError) as error:
            last_error = type(error).__name__
        time.sleep(0.25)
    raise RuntimeError(f"Hermes dashboard readiness timed out: {last_error}")


def rpc_frame(request_id: str, method: str, params: dict[str, Any]) -> str:
    return json.dumps(
        {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params},
        separators=(",", ":"),
    )


async def receive_rpc(websocket: Any, request_id: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    events: list[dict[str, Any]] = []
    while True:
        frame = json.loads(await asyncio.wait_for(websocket.recv(), timeout=60))
        if frame.get("id") == request_id:
            return frame, events
        if frame.get("method") != "event":
            raise AssertionError(f"unexpected RPC frame before {request_id}")
        events.append(frame)


def create_params(
    capability: str,
    edge_base_url: str,
    *,
    enabled_toolsets: list[str] | None = None,
    route_provider: str = ROUTE_PROVIDER,
) -> dict[str, Any]:
    return {
        "title": "Company OS C3 contract test",
        "cols": 120,
        "messages": EXPECTED_MESSAGES[:-1],
        "contained_message_authority": True,
        "company_os_contained_session_token": capability,
        "company_os_local_runtime": {
            "base_url": edge_base_url,
            "model_id": ENDPOINT_MODEL,
            "api_key": "local-only-key",
        },
        "provider": route_provider,
        "model": ROUTE_MODEL,
        "reasoning_effort": None,
        "max_output_tokens": 8000,
        "enabled_toolsets": [] if enabled_toolsets is None else enabled_toolsets,
        "fallback_models": [],
        "close_on_disconnect": True,
    }


def assert_rejected(frame: dict[str, Any], expected_code: int) -> None:
    assert frame.get("error", {}).get("code") == expected_code, frame
    assert "result" not in frame, frame


def assert_session_info(info: dict[str, Any], *, live: bool) -> None:
    assert info.get("contained_message_authority") is True, info
    assert info.get("company_os_route_provider") == ROUTE_PROVIDER, info
    assert info.get("company_os_route_model") == ROUTE_MODEL, info
    assert info.get("company_os_endpoint_model") == ENDPOINT_MODEL, info
    assert info.get("tools") == {}, info
    if live:
        assert info.get("provider") == "custom", info
        assert info.get("model") == ENDPOINT_MODEL, info
        assert info.get("reasoning_effort") in (None, ""), info
        assert info.get("version"), info


async def exercise_gateway(port: int, dashboard_token: str, capability: str, edge_url: str) -> dict[str, Any]:
    websocket_url = f"ws://127.0.0.1:{port}/api/ws?token={dashboard_token}"
    async with websockets.connect(websocket_url, open_timeout=10, close_timeout=5) as websocket:
        break_wires: dict[str, bool] = {}
        for name, params, error_code in [
            ("wrong_capability", create_params("x" * 43, edge_url), 4003),
            (
                "nonempty_tools",
                create_params(capability, edge_url, enabled_toolsets=["terminal"]),
                4002,
            ),
            (
                "wrong_route_provider",
                create_params(capability, edge_url, route_provider="custom"),
                4002,
            ),
        ]:
            request_id = f"break-{name}"
            await websocket.send(rpc_frame(request_id, "session.create", params))
            frame, _events = await receive_rpc(websocket, request_id)
            assert_rejected(frame, error_code)
            break_wires[name] = True

        create_id = "valid-create"
        await websocket.send(
            rpc_frame(create_id, "session.create", create_params(capability, edge_url))
        )
        create, create_events = await receive_rpc(websocket, create_id)
        assert "error" not in create, create
        result = create.get("result") or {}
        session_id = result.get("session_id")
        stored_session_id = result.get("stored_session_id")
        assert isinstance(session_id, str) and session_id, result
        assert isinstance(stored_session_id, str) and stored_session_id, result
        assert_session_info(result.get("info") or {}, live=False)

        prompt_id = "valid-prompt"
        await websocket.send(
            rpc_frame(
                prompt_id,
                "prompt.submit",
                {"session_id": session_id, "text": EXPECTED_MESSAGES[-1]["content"]},
            )
        )
        prompt_acknowledged = False
        live_info_seen = False
        completion: dict[str, Any] | None = None
        event_types = [
            event.get("params", {}).get("type") for event in create_events
        ]
        while not (prompt_acknowledged and live_info_seen and completion is not None):
            frame = json.loads(await asyncio.wait_for(websocket.recv(), timeout=120))
            if frame.get("id") == prompt_id:
                assert frame.get("result", {}).get("status") == "streaming", frame
                prompt_acknowledged = True
                continue
            assert frame.get("method") == "event", frame
            params = frame.get("params") or {}
            if params.get("session_id") != session_id:
                continue
            event_type = params.get("type")
            event_types.append(event_type)
            payload = params.get("payload") or {}
            if event_type == "session.info":
                assert_session_info(payload, live=True)
                live_info_seen = True
            elif event_type == "message.complete":
                assert payload.get("status") == "complete", payload
                assert payload.get("text") == EXPECTED_ANSWER, payload
                completion = payload
            elif event_type == "error":
                raise AssertionError("Hermes emitted an error event")
            elif event_type not in {
                "message.start",
                "message.delta",
                "reasoning.available",
                "reasoning.delta",
                "thinking.delta",
                "status.update",
            }:
                raise AssertionError(f"unsupported contained event: {event_type}")

        close_id = "valid-close"
        await websocket.send(
            rpc_frame(close_id, "session.close", {"session_id": session_id})
        )
        close, _events = await receive_rpc(websocket, close_id)
        assert close.get("result", {}).get("closed") is True, close
        return {
            "breakWires": break_wires,
            "sessionId": session_id,
            "storedSessionId": stored_session_id,
            "eventTypes": event_types,
            "completion": completion,
        }


def validate_edge(state: EdgeState) -> dict[str, Any]:
    with state.lock:
        requests = list(state.chat_requests)
        auth_headers = list(state.auth_headers)
        unexpected_paths = list(state.unexpected_paths)
    assert len(requests) == 1, requests
    request = requests[0]
    assert request.get("model") == ENDPOINT_MODEL, request
    assert request.get("messages") == EXPECTED_MESSAGES, request.get("messages")
    assert "tools" not in request, request
    assert "tool_choice" not in request, request
    assert "reasoning" not in request, request
    assert "reasoning_effort" not in request, request
    assert "thinking" not in request, request
    assert request.get("max_tokens", request.get("max_completion_tokens")) == 8000, request
    assert auth_headers == ["Bearer local-only-key"], auth_headers
    assert unexpected_paths == [], unexpected_paths
    return {
        "chatCallCount": len(requests),
        "model": request.get("model"),
        "messages": request.get("messages"),
        "hasTools": "tools" in request,
        "hasToolChoice": "tool_choice" in request,
        "maxOutputTokens": request.get("max_tokens", request.get("max_completion_tokens")),
        "authorizationShape": "bearer-present" if auth_headers[0].startswith("Bearer ") else "invalid",
    }


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--source",
        default=os.environ.get("COMPANY_OS_HERMES_PATCHED_SOURCE"),
        help="Fresh Hermes source tree after the Company OS patch set is applied.",
    )
    parser.add_argument(
        "--python",
        default=os.environ.get(
            "COMPANY_OS_HERMES_PYTHON",
            str(Path.home() / ".hermes" / "hermes-agent" / "venv" / "bin" / "python"),
        ),
    )
    parser.add_argument("--evidence")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if not args.source:
        raise SystemExit("--source or COMPANY_OS_HERMES_PATCHED_SOURCE is required")
    source = Path(args.source).resolve()
    python = Path(args.python).expanduser()
    for required in [source / "tui_gateway" / "server.py", python]:
        if not required.exists():
            raise SystemExit(f"required path is missing: {required}")

    dashboard_port = free_port()
    edge_port = free_port()
    dashboard_token = "dashboard-contract-token"
    capability = "c" * 43
    state = EdgeState()
    LocalModelHandler.state = state
    edge = ThreadingHTTPServer(("127.0.0.1", edge_port), LocalModelHandler)
    edge_thread = threading.Thread(target=edge.serve_forever, daemon=True)
    edge_thread.start()

    with tempfile.TemporaryDirectory(prefix="company-os-c3-hermes-") as directory:
        home = Path(directory) / "hermes-home"
        home.mkdir(parents=True)
        (home / "config.yaml").write_text(
            "model:\n"
            f"  default: {ENDPOINT_MODEL}\n"
            "  provider: custom\n"
            f"  base_url: http://127.0.0.1:{edge_port}/v1\n"
            "  api_key: local-only-key\n"
            "agent:\n"
            "  reasoning_effort: medium\n"
            "max_tokens: 8000\n",
            encoding="utf-8",
        )
        env = dict(os.environ)
        for name in list(env):
            if name.endswith("_API_KEY") or name in {
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            }:
                env.pop(name, None)
        env.update(
            {
                "PYTHONPATH": str(source),
                "HERMES_HOME": str(home),
                "HERMES_DASHBOARD_SESSION_TOKEN": dashboard_token,
                "COMPANY_OS_HERMES_CONTAINED_SESSION_TOKEN": capability,
                "NO_PROXY": "127.0.0.1,localhost,::1",
                "no_proxy": "127.0.0.1,localhost,::1",
            }
        )
        # The runtime venv is an editable install whose .pth file can outrank
        # PYTHONPATH. Insert the candidate source at index zero inside the
        # interpreter so this proof cannot accidentally exercise an older
        # installed tree.
        launcher = (
            "import pathlib,sys;"
            f"sys.path.insert(0,{str(source)!r});"
            "import tui_gateway.server as candidate_server;"
            f"assert pathlib.Path(candidate_server.__file__).resolve()==pathlib.Path({str(source / 'tui_gateway' / 'server.py')!r}).resolve();"
            "print('C3_CANDIDATE_SOURCE_OK',flush=True);"
            "from hermes_cli.main import main;"
            "raise SystemExit(main())"
        )
        process = subprocess.Popen(
            [
                str(python),
                "-c",
                launcher,
                "dashboard",
                "--no-open",
                "--host",
                "127.0.0.1",
                "--port",
                str(dashboard_port),
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        try:
            wait_for_dashboard(dashboard_port, dashboard_token, process)
            gateway = asyncio.run(
                exercise_gateway(
                    dashboard_port,
                    dashboard_token,
                    capability,
                    f"http://127.0.0.1:{edge_port}/v1",
                )
            )
            edge_result = validate_edge(state)
            evidence = {
                "contract": "company-os.c3-contained-hermes-smoke.v1",
                "status": "PASS",
                "source": str(source),
                "route": {"provider": ROUTE_PROVIDER, "model": ROUTE_MODEL},
                "gateway": gateway,
                "providerEdge": edge_result,
            }
            if args.evidence:
                evidence_path = Path(args.evidence)
                evidence_path.parent.mkdir(parents=True, exist_ok=True)
                evidence_path.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
            print(json.dumps(evidence, indent=2))
            return 0
        except Exception:
            if process.poll() is None:
                process.terminate()
            try:
                output, _ = process.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                output, _ = process.communicate(timeout=5)
            redacted = (output or "").replace(dashboard_token, "[dashboard-token]").replace(
                capability, "[contained-capability]"
            )
            if redacted:
                print(redacted[-8000:])
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
            edge.shutdown()
            edge.server_close()
            edge_thread.join(timeout=5)


if __name__ == "__main__":
    raise SystemExit(main())
