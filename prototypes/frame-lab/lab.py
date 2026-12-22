"""Standalone synthetic MCP server. No production AgentBridge imports, data or input."""
import argparse
import base64
import hashlib
import io
import json
import os
import re
import secrets
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

URI = "ui://frame-lab/view.html"
MIME = "text/html;profile=mcp-app"
VERSION = "2025-11-25"
LOCK = threading.RLock()
RUNS = {}
SLOTS = threading.BoundedSemaphore(3)
RUN = {"type":"string","pattern":"^[a-zA-Z0-9_-]{8,48}$"}
CODES = {"type":"array","items":{"type":"string","pattern":"^[A-Z2-9]{6}$"},"minItems":1,"maxItems":3}


def tool(name, desc, **params):
    props = {"run": RUN, **params}
    return dict(name=name, description=desc, inputSchema=dict(type="object", properties=props,
                required=list(props), additionalProperties=False),
                annotations=dict(readOnlyHint=True, destructiveHint=False, openWorldHint=False))


TOOLS = [
    tool("lab_stream", "SSE test. Use a unique run ID. ACK intermediate frames in order using lab_ack before END. Requires progressToken.",
         mode=dict(type="string", enum=["image", "text"])),
    tool("lab_ack", "Submit all codes read from this run in order, exactly once. Never guess.", codes=CODES),
    tool("lab_widget", "Open a test widget. Images are sent only via the UI context bridge."),
    tool("lab_observe", "Observe three changes in an isolated test page and return all screenshots together."),
    tool("lab_action", "Click Reveal in a private test page, automatically return its resulting screenshot."),
]
TOOLS[2]["_meta"] = {"ui": {"resourceUri": URI}, "openai/outputTemplate": URI}
WIDGET = Path(__file__).with_name("widget.html").read_text(encoding="utf8")


def elapsed(start):
    return round((time.perf_counter() - start) * 1000, 2)


def log(event, **data):
    with LOCK:
        with config.log.open("a", encoding="utf8") as out:
            print(json.dumps(dict(time=time.time(), event=event, **data)), file=out)


def image(png):
    return dict(type="image", mimeType="image/png", data=base64.b64encode(png).decode())


def card(code, i):
    canvas = Image.new("RGB", (480, 180), "#f5f8ff")
    draw = ImageDraw.Draw(canvas)
    draw.rectangle((0, 0, 12, 180), fill=["#1365bb","#d83c53","#088976"][i])
    draw.text((38, 24), f"FRAME   {i + 1:02d}", font=ImageFont.truetype("consolab.ttf", 22), fill="#40627b")
    draw.text((240, 105), code, anchor="mm", font=ImageFont.truetype("consolab.ttf", 88), fill="#0b253c")
    buf = io.BytesIO()
    canvas.save(buf, "PNG")
    return image(buf.getvalue())


def browser_frames(state, codes, action):
    # This renderer has no navigation, desktop control, user profile or arbitrary script argument.
    from playwright.sync_api import sync_playwright
    with sync_playwright() as pw:
        browser = pw.chromium.launch(channel=config.browser, headless=True)
        try:
            page = browser.new_page(viewport={"width":480, "height":200}, offline=True)
            page.set_content("""<body style="margin:0;background:#ecf7f5;font:22px Consolas;color:#134350">
                <main style="padding:20px">FRAME LAB <span id="phase"></span>
                <div id="code" style="text-align:center;font:bold 72px Consolas"></div>
                <button id="reveal" style="font:18px Arial" onclick="document.querySelector('#code').textContent=this.dataset.value; this.textContent='Revealed';this.disabled=true">Reveal</button>
                </main></body>""")
            output = []
            for i, code in enumerate(codes):
                if action:
                    button = page.locator("#reveal")
                    button.evaluate("(el,v)=>el.dataset.value=v", code)
                    button.click()
                    log("action_done",run=state["run"],ms=elapsed(state["start"]))
                    page.wait_for_selector("#reveal:disabled")
                else:
                    page.evaluate("""([n,v])=>{
                      document.querySelector('#phase').textContent=' / '+n;
                      document.querySelector('#code').textContent=v;
                      document.querySelector('#reveal').hidden=true
                    }""", [i+1, code])
                    page.wait_for_timeout(180)
                before = time.perf_counter()
                snap = page.screenshot(type="png")
                log("capture", run=state["run"], index=i+1, capture_ms=elapsed(before),
                    from_start_ms=elapsed(state["start"]), sha256=hashlib.sha256(snap).hexdigest())
                output.append(image(snap))
            return output
        finally:
            browser.close()


def result(message, **extra):
    return dict(content=[dict(type="text", text=message)], **extra)


def validate(name, args):
    spec = next((t["inputSchema"] for t in TOOLS if t["name"] == name), None)
    if not spec or not isinstance(args, dict) or set(args) != set(spec["required"]):
        raise ValueError("Invalid tool or arguments")
    if not isinstance(args["run"], str) or not re.fullmatch(RUN["pattern"], args["run"]):
        raise ValueError("Invalid run ID")
    if "mode" in args and args["mode"] not in ["image", "text"]:
        raise ValueError("Invalid mode")
    if "codes" in args:
        codes = args["codes"]
        if not isinstance(codes, list) or not 1 <= len(codes) <= 3 or not all(
            isinstance(c, str) and re.fullmatch(CODES["items"]["pattern"], c) for c in codes):
            raise ValueError("Invalid code list")


def ack(run, codes):
    with LOCK:
        s = RUNS.get(run)
        if not s or s.get("attempt") or time.perf_counter()-s["start"] > 300:
            return result("Unknown, expired or already answered run", isError=True)
        s["attempt"] = True
        now = elapsed(s["start"])
        correct = s["sent"] == len(s["codes"]) and s["codes"] == codes
        early = s["stream"] and not s["closed"] and correct
        info = dict(run=run, correct=correct, beforeFinal=early, elapsedMs=now,
                    afterLastMs=round(now-s["last"], 2), toolCalls=2)
        log("ack", **info, submitted=codes)
        return result(json.dumps(info), structuredContent=info)


class Lab(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, obj=None):
        body = json.dumps(obj).encode() if obj is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(405)

    do_DELETE = do_GET

    def do_POST(self):
        if self.path != config.path:
            return self.reply(404)
        if self.headers.get("Origin") not in (None, "https://chatgpt.com", "https://chat.openai.com"):
            return self.reply(403)
        if self.headers.get_content_type() != "application/json":
            return self.reply(415)
        request_id = None
        try:
            n = int(self.headers.get("Content-Length", "0"))
            if not 1 <= n <= 65536:
                return self.reply(413)
            body = json.loads(self.rfile.read(n))
            if not isinstance(body, dict) or body.get("jsonrpc") != "2.0":
                raise ValueError("Expected JSON-RPC 2.0")
            request_id = body.get("id")
            method = body["method"]
            params = body.get("params", {})
            if not isinstance(params, dict):
                raise ValueError("Invalid parameters")
            if request_id is None and method.startswith("notifications/"):
                return self.reply(202)
            if method == "initialize":
                version = params.get("protocolVersion")
                data = dict(protocolVersion=version if version in ("2025-03-26","2025-06-18",VERSION) else VERSION,
                            capabilities={"tools":{}, "resources":{}},
                            serverInfo=dict(name="AgentBridge Frame Lab",version="0.1.0"))
                log("initialize", version=version, client=str(params.get("clientInfo",{}).get("name"))[:60])
            elif method == "ping":
                data = {}
            elif method == "tools/list":
                data = dict(tools=TOOLS)
            elif method == "resources/list":
                data = dict(resources=[dict(uri=URI,name="Frame Lab",mimeType=MIME)])
            elif method == "resources/templates/list":
                data = dict(resourceTemplates=[])
            elif method == "resources/read" and params.get("uri") == URI:
                data = dict(contents=[dict(uri=URI,mimeType=MIME,text=WIDGET)])
            elif method == "tools/call":
                name, args = params["name"], params.get("arguments")
                validate(name, args)
                run = args["run"]
                token = params.get("_meta",{}).get("progressToken")
                log("call", name=name, run=run, hasToken=token is not None)
                if name == "lab_ack":
                    data = ack(run, args["codes"])
                elif name == "lab_stream" and type(token) not in (int,str):
                    data = result("No progressToken supplied by client", isError=True)
                elif not SLOTS.acquire(False):
                    data = result("Busy", isError=True)
                else:
                    try:
                        return self.run_trial(request_id, name, args, token)
                    finally:
                        SLOTS.release()
            else:
                return self.reply(200,dict(jsonrpc="2.0",id=request_id,error=dict(code=-32601,message="Unknown method")))
            self.reply(200,dict(jsonrpc="2.0",id=request_id,result=data))
        except (BrokenPipeError,ConnectionResetError,TimeoutError):
            log("disconnected")
        except (ValueError,TypeError,KeyError,AttributeError):
            self.reply(200,dict(jsonrpc="2.0",id=request_id,error=dict(code=-32602,message="Invalid request")))

    def event(self, body):
        self.wfile.write(("event: message\ndata: "+json.dumps(body)+"\n\n").encode())
        self.wfile.flush()

    def run_trial(self, rid, name, args, token):
        run = args["run"]
        stream = name == "lab_stream"
        count = 1 if name == "lab_action" else 3
        codes = ["".join(secrets.choice("ABCDEFGHJKLMNPQRSTUVWXYZ23456789") for _ in range(6)) for _ in range(count)]
        s = dict(run=run, start=time.perf_counter(), stream=stream, sent=0, closed=False, codes=codes, last=0)
        with LOCK:
            for key in list(RUNS):
                if time.perf_counter()-RUNS[key]["start"] > 300:
                    del RUNS[key]
            if run in RUNS or len(RUNS)>=256:
                return self.reply(200,dict(jsonrpc="2.0",id=rid,result=result("Use a fresh run ID or wait",isError=True)))
            RUNS[run] = s
        envelope = dict(jsonrpc="2.0",id=rid)
        if stream:
            self.send_response(200)
            self.send_header("Content-Type","text/event-stream")
            self.send_header("Cache-Control","no-cache, no-transform")
            self.send_header("X-Accel-Buffering","no")
            self.end_headers()
            try:
                for i, code in enumerate(codes):
                    if i:
                        time.sleep(config.interval)
                    p = dict(progressToken=token, progress=i+1, total=count, message=f"Frame {i+1} / {count}")
                    if args["mode"] == "text":
                        p["message"] += " "+code
                    else:
                        p["_meta"] = {"frame-lab.local/image":card(code,i)}
                    with LOCK:
                        s.update(sent=i+1, last=elapsed(s["start"]))
                        log("frame",run=run,index=i+1,ms=s["last"],mode=args["mode"])
                    self.event(dict(jsonrpc="2.0",method="notifications/progress",params=p))
                time.sleep(config.hold)
                with LOCK:
                    s["closed"] = True
                    log("final",run=run,ms=elapsed(s["start"]))
                self.event(dict(**envelope,result=result("END")))
            finally:
                with LOCK:
                    s["closed"] = True
            return
        try:
            if name == "lab_widget":
                data = result("Test cards delivered to the widget.",_meta=dict(frames=[card(c,i) for i,c in enumerate(codes)]))
            else:
                data = dict(content=browser_frames(s,codes,name=="lab_action"))
            with LOCK:
                s.update(sent=count, last=elapsed(s["start"]), closed=True)
                log("final",run=run,ms=s["last"])
        except Exception as exc:
            log("renderer_error",run=run,error=type(exc).__name__)
            data = result("Test renderer unavailable. Check local browser installation.",isError=True)
        self.reply(200,dict(**envelope,result=data))


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port",type=int,default=18763)
    ap.add_argument("--path",default="/mcp")
    ap.add_argument("--log",type=Path,default=Path("frame-lab.jsonl"))
    ap.add_argument("--hold",type=float,default=30)
    ap.add_argument("--interval",type=float,default=1)
    ap.add_argument("--browser",choices=["chrome","msedge"],default="chrome")
    config=ap.parse_args()
    if not 0.1<=config.interval<=5 or not 0.2<=config.hold<=90 or not re.fullmatch(r"/[a-zA-Z0-9_/-]+",config.path):
        ap.error("Invalid timing or path")
    with ThreadingHTTPServer(("127.0.0.1",config.port),Lab) as server:
        log("start",pid=os.getpid(),port=config.port)
        server.serve_forever()

