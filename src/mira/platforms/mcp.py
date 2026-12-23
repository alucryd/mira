"""Authenticated Streamable HTTP endpoint for the main Mira app."""

from __future__ import annotations

from collections.abc import AsyncIterator
from contextlib import asynccontextmanager, nullcontext

import httpx
from starlette.requests import Request
from starlette.responses import JSONResponse
from starlette.types import ASGIApp, Receive, Scope, Send

from mira.dashboard import api
from mira.dashboard.db import MCP_KEY_PREFIX
from mira.mcp_server import create_server


class MCPHttp:
    def __init__(self, dashboard: ASGIApp, *, allow_writes: bool) -> None:
        self.dashboard = dashboard
        # Separate tool registries keep both discovery and execution scoped,
        # even when different callers use the endpoint concurrently.
        self.reader = create_server()
        self.writer = create_server(allow_writes=True) if allow_writes else None
        self.read_app = self.reader.streamable_http_app()
        self.write_app = self.writer.streamable_http_app() if self.writer else None

    @asynccontextmanager
    async def run(self) -> AsyncIterator[None]:
        async with (
            self.reader.session_manager.run(),
            self.writer.session_manager.run() if self.writer else nullcontext(),
        ):
            yield

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        request = Request(scope)
        # Native MCP clients normally omit Origin. Reject cross-origin browsers
        # and never let a browser's ambient dashboard cookie authorize MCP.
        origin = request.headers.get("origin")
        if origin is not None and origin != f"{request.url.scheme}://{request.url.netloc}":
            await JSONResponse({"error": "Invalid origin"}, status_code=403)(scope, receive, send)
            return
        scheme, _, token = request.headers.get("authorization", "").partition(" ")
        # Match AuthMiddleware. Parallel worker threads cannot safely reuse
        # the same SQLite session lookup on the shared dashboard connection.
        user = None
        allow_writes = False
        if scheme.lower() == "bearer" and token:
            if token.startswith(MCP_KEY_PREFIX):
                identity = api._app_db.validate_mcp_key(token)
                if identity is not None:
                    user, allow_writes = identity
            else:
                user = api._app_db.validate_session(token)
                allow_writes = True
        if user is None:
            await JSONResponse(
                {"error": "A valid Mira session or MCP API key is required"},
                status_code=401,
                headers={"WWW-Authenticate": "Bearer"},
            )(scope, receive, send)
            return

        allow_writes = allow_writes and self.write_app is not None

        # Forward the identity only inside ASGI. No dashboard sessions are
        # minted, and a key cannot be reused as a cookie or access /api/auth.
        async def authenticated(inner: Scope, receive: Receive, send: Send) -> None:
            if inner["path"].startswith("/api/auth/") or (
                not allow_writes and inner["method"] != "GET"
            ):
                await JSONResponse({"error": "Forbidden"}, status_code=403)(inner, receive, send)
                return
            inner["mira.mcp_user"] = user
            await self.dashboard(inner, receive, send)

        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=authenticated, raise_app_exceptions=False),
            base_url="http://mira",
        ) as client:
            request.state.mira_client = client
            app = self.write_app if allow_writes and self.write_app else self.read_app
            await app(scope, receive, send)
