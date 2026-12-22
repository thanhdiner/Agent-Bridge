"""Single-user, ephemeral OAuth for the synthetic fixture only."""
import re
import secrets
import time
from mcp.server.auth.provider import (AccessToken, AuthorizationCode, AuthorizeError,
    RegistrationError, TokenError, construct_redirect_uri)
from mcp.shared.auth import OAuthToken
from starlette.responses import HTMLResponse, RedirectResponse, Response

ORIGIN = "https://your-domain.ngrok-free.dev"
RESOURCE = ORIGIN + "/capture-dev/mcp"
SCOPE = "fixture"
CALLBACK = r"https://chatgpt\.com/(connector/oauth/[A-Za-z0-9_-]+|connector_platform_oauth_redirect)"


class Provider:
    def __init__(self):
        self.clients, self.pending, self.codes, self.tokens = {}, {}, {}, {}
        self.pin = secrets.token_hex(8)
        self.attempts = 0

    async def register_client(self, client_info):
        if len(self.clients) >= 32 or not client_info.redirect_uris or any(
                not re.fullmatch(CALLBACK, str(uri)) for uri in client_info.redirect_uris):
            raise RegistrationError("invalid_redirect_uri")
        self.clients[client_info.client_id] = client_info

    async def get_client(self, client_id):
        return self.clients.get(client_id)

    async def authorize(self, client, params):
        if (params.resource not in (None, RESOURCE) or not params.code_challenge
                or set(params.scopes or []) - {SCOPE} or not self.pin
                or not re.fullmatch(CALLBACK, str(params.redirect_uri))):
            raise AuthorizeError("access_denied")
        self.pending = {k:v for k,v in self.pending.items() if v[0] > time.time()}
        if len(self.pending) >= 32:
            raise AuthorizeError("access_denied")
        nonce = secrets.token_urlsafe(32)
        self.pending[nonce] = (time.time()+180, client.client_id, params)
        return ORIGIN + "/approve/" + nonce

    async def approve(self, request):
        nonce = request.path_params["nonce"]
        item = self.pending.get(nonce)
        if not item or item[0] < time.time() or not self.pin or self.attempts >= 6:
            return Response(status_code=403)
        headers = {"Cache-Control":"no-store", "Referrer-Policy":"same-origin",
                   "Content-Security-Policy":"default-src 'none'; frame-ancestors 'none'; base-uri 'none'"}
        if request.method == "GET":
            return HTMLResponse("""<h2>AgentBridge Capture Dev</h2>
            <p>Allow ChatGPT for 15 minutes to click the synthetic test window and read its image.
            Enter the one-time code shown on DINER only if you initiated this connection.</p>
            <form method=post><input type=password name=pin autocomplete=off maxlength=16 required>
            <button>Allow fixture access</button></form>""",headers=headers)
        origin = request.headers.get("origin")
        sec_fetch_site = request.headers.get("sec-fetch-site")
        if origin != ORIGIN and not (origin == "null" and sec_fetch_site == "same-origin"):
            return Response(status_code=403)
        raw = (await request.form()).get("pin","")
        if not isinstance(raw,str) or not self.pin or not secrets.compare_digest(raw.encode(), self.pin.encode()):
            self.attempts += 1
            return Response(status_code=403)
        self.pin = None
        self.pending.clear()
        _, cid, params = item
        code = secrets.token_urlsafe(32)
        self.codes[code] = AuthorizationCode(code=code, client_id=cid, scopes=[SCOPE],
            expires_at=time.time()+60, resource=RESOURCE, subject="fixture-owner",
            code_challenge=params.code_challenge, redirect_uri=params.redirect_uri,
            redirect_uri_provided_explicitly=params.redirect_uri_provided_explicitly)
        return RedirectResponse(construct_redirect_uri(str(params.redirect_uri),code=code,
            state=params.state),status_code=303,headers=headers)

    async def load_authorization_code(self, client, authorization_code):
        c = self.codes.get(authorization_code)
        if c and c.client_id == client.client_id and c.expires_at > time.time():
            return c

    async def exchange_authorization_code(self, client, authorization_code):
        c = await self.load_authorization_code(client, authorization_code.code)
        if not c or not self.codes.pop(c.code,None):
            raise TokenError("invalid_grant")
        key = secrets.token_urlsafe(32)
        self.tokens[key] = AccessToken(token=key, client_id=c.client_id, subject=c.subject,
            resource=RESOURCE, scopes=[SCOPE], expires_at=int(time.time())+900)
        return OAuthToken(access_token=key, expires_in=900, scope=SCOPE)

    async def load_access_token(self, token):
        t = self.tokens.get(token)
        if t and t.expires_at > time.time() and t.resource == RESOURCE:
            return t

    async def load_refresh_token(self, client, refresh_token):
        return None

    async def revoke_token(self, token):
        self.tokens.pop(token.token,None)


