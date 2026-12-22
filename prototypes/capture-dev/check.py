"""Offline ASGI OAuth test. No desktop calls or public listener."""
import asyncio
import base64
import hashlib
import secrets
import time
from urllib.parse import urlsplit, parse_qs
import httpx
from server import app, provider, ORIGIN, RESOURCE, SCOPE


async def check():
    import logging
    logging.disable(logging.CRITICAL)
    async with app.router.lifespan_context(app), httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app),base_url=ORIGIN) as c:
        listing=dict(jsonrpc="2.0",id=1,method="tools/list",params={})
        headers={"accept":"application/json, text/event-stream"}
        async def tools():
            return await c.post("/capture-dev/mcp",json=listing,headers=headers)
        assert (await tools()).status_code==401
        headers["authorization"]="Bearer invalid"
        assert (await tools()).status_code==401
        assert (await c.get("/.well-known/oauth-protected-resource/capture-dev/mcp")).json()["resource"]==RESOURCE
        print("PASS no auth, invalid bearer, resource metadata")
        callback="https://chatgpt.com/connector/oauth/test"
        info=dict(redirect_uris=[callback],token_endpoint_auth_method="client_secret_post",
                  grant_types=["authorization_code","refresh_token"],response_types=["code"],scope=SCOPE)
        assert (await c.post("/register",json=dict(info,redirect_uris=["https://example.org/"]))).status_code==400
        client=(await c.post("/register",json=info)).json()
        verifier=secrets.token_urlsafe(48)
        challenge=base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip("=")
        args=dict(client_id=client["client_id"],scope=SCOPE,state="demo",response_type="code",
                  redirect_uri=callback,resource=RESOURCE,code_challenge=challenge,code_challenge_method="S256")
        auth=await c.get("/authorize",params=args)
        url=auth.headers["location"]
        assert url.startswith(ORIGIN+"/approve/")
        async def approve(pin):
            return await c.post(url,data=dict(pin=pin),headers={"origin":ORIGIN})
        assert (await approve("wrong")).status_code==403
        pin=provider.pin
        response=await approve(pin)
        assert (await approve(pin)).status_code==403
        code=parse_qs(urlsplit(response.headers["location"]).query)["code"][0]
        print("PASS redirect allowlist, one-time local approval")
        body=dict(client_id=client["client_id"],client_secret=client["client_secret"],code=code,
            grant_type="authorization_code",redirect_uri=callback,resource=RESOURCE,code_verifier=verifier)
        assert (await c.post("/token",data=dict(body,code_verifier="a"*64))).status_code==400
        token=(await c.post("/token",data=body)).json()["access_token"]
        assert (await c.post("/token",data=body)).status_code==400
        headers["authorization"]="Bearer "+token
        result=await tools()
        assert {t["name"] for t in result.json()["result"]["tools"]}=={"screen_click","window_screenshot","capture_ack"}
        provider.tokens[token].expires_at=int(time.time())-1
        assert (await tools()).status_code==401
        print("PASS PKCE, code replay rejected, authorized discovery 3 tools, expired token rejected")
        import server
        from types import SimpleNamespace
        saved=server.log
        events=[]
        server.log=lambda kind,**fields: events.append((kind,fields))
        try:
            server.fixture=SimpleNamespace(code="ABC234",painted=time.perf_counter())
            for code,expected in [("ABC235",False),("ABC234",True)]:
                server.trial=dict(run="offline",mode="window",ready=True,start=time.perf_counter())
                assert server.capture_ack(code)["correct"] is expected
                try:
                    server.capture_ack(code)
                except ValueError:
                    pass
                else:
                    raise AssertionError("duplicate ACK accepted")
            assert len(events)==2
            server.trial=dict(run="short",mode="off",ready=True,start=time.perf_counter())
            try:
                server.capture_ack("ABC23")
            except ValueError:
                assert server.trial is None
                assert events[-1]==("invalid_ack",dict(run="short",receivedLength=5,expectedLength=6))
            else:
                raise AssertionError("short ACK accepted")
            print("PASS 5-character ACK diagnosed and consumed without logging code")
            print("PASS offline ACK match, mismatch, duplicate rejection")
        finally:
            server.fixture=None
            server.log=saved


if __name__=="__main__":
    asyncio.run(check())


