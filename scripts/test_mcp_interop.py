"""Run the opt-in MCP interoperability test against local SDKs and optionally Learn."""
import argparse
import asyncio
import os
from pathlib import Path
import secrets
import shutil
import socket

from mcp.server.fastmcp import FastMCP
from starlette.responses import Response
import uvicorn


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--learn", action="store_true", help="also list Microsoft Learn tools over HTTPS")
    parser.add_argument("--rounds", type=int, default=10)
    args = parser.parse_args()
    filesystem = shutil.which("mcp-server-filesystem")
    if not filesystem or args.rounds < 1:
        parser.error("Put mcp-server-filesystem on PATH and specify at least one round")

    server = FastMCP("compat", stateless_http=True, log_level="WARNING")
    token = secrets.token_urlsafe(24)

    @server.tool()
    async def double(value: int) -> int:
        return value * 2

    app = server.streamable_http_app()

    async def authenticated(scope, receive, send):
        if scope["type"] == "http":
            header = dict(scope["headers"]).get(b"authorization")
            if header != f"Bearer {token}".encode():
                return await Response(status_code=401)(scope, receive, send)
        await app(scope, receive, send)

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
        http = uvicorn.Server(uvicorn.Config(authenticated, log_level="warning"))
        task = asyncio.create_task(http.serve(sockets=[sock]))
        try:
            while not http.started:
                if task.done():
                    await task
                    raise RuntimeError("HTTP server failed to start")
                await asyncio.sleep(0.02)
            env = dict(os.environ, VELA_TEST_FS=filesystem, VELA_TEST_PORT=str(port),
                       VELA_TEST_TOKEN=token, VELA_TEST_ROUNDS=str(args.rounds),
                       VELA_TEST_LEARN=str(int(args.learn)))
            proc = await asyncio.create_subprocess_exec(
                "cargo", "test", "--offline", "-p", "vela-core", "--test", "mcp_stdio",
                "--", "--interop", env=env, cwd=Path(__file__).resolve().parents[1])
            return await proc.wait()
        finally:
            http.should_exit = True
            await task


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
