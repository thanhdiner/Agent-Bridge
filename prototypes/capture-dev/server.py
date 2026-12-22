import asyncio
import json
import logging
import re
import secrets
import time
from contextlib import asynccontextmanager
from typing import Literal

import uvicorn
from mcp.server.auth.settings import AuthSettings, ClientRegistrationOptions
from mcp.server.fastmcp import FastMCP
from mcp.server.transport_security import TransportSecuritySettings
from mcp.types import CallToolResult, ToolAnnotations
from starlette.routing import Route
from starlette.middleware.trustedhost import TrustedHostMiddleware

from auth import ORIGIN, RESOURCE, SCOPE, Provider
from fixture import Fixture, OUT

HOST = ORIGIN.split("//")[1]
provider = Provider()
fixture = None
trial = None
budget = 16


def log(event, **fields):
    with (OUT/"capture-events.jsonl").open("a",encoding="utf8") as f:
        print(json.dumps(dict(time=time.time(), event=event, **fields)),file=f)


async def pump():
    while True:
        fixture.tick()
        await asyncio.sleep(.025)


@asynccontextmanager
async def lifespan(server):
    global fixture
    fixture = Fixture()
    task = asyncio.create_task(pump())
    try:
        yield {}
    finally:
        task.cancel()
        fixture.close()


mcp = FastMCP("AgentBridge Capture Dev",host="127.0.0.1",port=18775,stateless_http=True,
    json_response=True,streamable_http_path="/capture-dev/mcp",
    transport_security=TransportSecuritySettings(enable_dns_rebinding_protection=True,
        allowed_hosts=[HOST],allowed_origins=[ORIGIN,"https://chatgpt.com"]),
    auth_server_provider=provider,auth=AuthSettings(issuer_url=ORIGIN,resource_server_url=RESOURCE,
        validate_token_resource=True,required_scopes=[SCOPE],
        client_registration_options=ClientRegistrationOptions(enabled=True,valid_scopes=[SCOPE],default_scopes=[SCOPE])))

meta={"securitySchemes":[{"type":"oauth2","scopes":[SCOPE]}]}


def hints(read=False):
    return ToolAnnotations(readOnlyHint=read,destructiveHint=False,openWorldHint=False,idempotentHint=False)


@mcp.tool(annotations=hints(),meta=meta)
def screen_click(autoScreenshot:Literal["window","off"]) -> CallToolResult:
    """Click the center of the isolated Windows test fixture once. window includes the PNG. off requires window_screenshot."""
    global trial, budget
    if budget <= 0:
        raise ValueError("Test limit reached")
    budget -= 1
    trial = None
    start = time.perf_counter()
    result = fixture.call(autoScreenshot)
    trial = dict(run=secrets.token_hex(5),mode=autoScreenshot,start=start,ready=autoScreenshot=="window")
    log("click",run=trial["run"],mode=autoScreenshot,symbols=len(fixture.code),ms=round((time.perf_counter()-start)*1000,2))
    return result


@mcp.tool(annotations=hints(True),meta=meta)
def window_screenshot() -> CallToolResult:
    """One PNG of the test fixture after a click with autoScreenshot off."""
    if not trial or trial["ready"]:
        raise ValueError("No pending capture")
    result = fixture.call("snapshot")
    trial["ready"]=True
    log("snapshot",run=trial["run"],sinceClickMs=round((time.perf_counter()-trial["start"])*1000,2))
    return result


@mcp.tool(annotations=hints(),meta=meta)
def capture_ack(code:str) -> dict:
    """Submit the six characters you actually saw in the PNG, once. Never guess."""
    global trial
    if not trial or not trial["ready"]:
        raise ValueError("No pending image")
    if not re.fullmatch("[A-Z2-9]{6}",code):
        log("invalid_ack",run=trial["run"],receivedLength=len(code),expectedLength=len(fixture.code))
        trial=None
        raise ValueError("Expected exactly six characters. Start a new trial.")
    now=time.perf_counter()
    record=dict(run=trial["run"],mode=trial["mode"],correct=secrets.compare_digest(code,fixture.code),
        paintToAckMs=round((now-fixture.painted)*1000,2),clickToAckMs=round((now-trial["start"])*1000,2),
        callsWithAck=2 if trial["mode"]=="window" else 3)
    trial=None
    log("ack",**record)
    return record


app = mcp.streamable_http_app()
app.routes.append(Route("/approve/{nonce}", provider.approve,methods=["GET","POST"]))
app.add_middleware(TrustedHostMiddleware,allowed_hosts=[HOST])

if __name__=="__main__":
    import tkinter as tk
    logging.disable(logging.CRITICAL)
    root=tk.Tk()
    root.title("DINER — Capture Dev OAuth")
    tk.Label(root,text="Personal ChatGPT only · one-time approval code").pack()
    tk.Label(root,text=provider.pin,font=("Consolas",18)).pack()
    tk.Button(root,text="Close code",command=root.withdraw).pack()
    root.protocol("WM_DELETE_WINDOW",root.withdraw)
    async def main():
        srv=uvicorn.Server(uvicorn.Config(app,host="127.0.0.1",port=18775,access_log=False,
            proxy_headers=False,log_config=None))
        async def gui():
            deadline=time.monotonic()+1200
            while not srv.should_exit:
                if provider.pin is None:
                    root.withdraw()
                root.update()
                if time.monotonic()>=deadline:
                    srv.should_exit=True
                await asyncio.sleep(.05)
        task=asyncio.create_task(gui())
        try:
            async with lifespan(None):
                await srv.serve()
        finally:
            task.cancel()
            root.destroy()
    asyncio.run(main())


