"""Standalone synthetic MCP server. No production AgentBridge imports, data or input."""
import argparse
import base64
import hashlib
import json
import os
import re
import secrets
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path



URI = "ui://video-lab/view.html"
PACK_URI = "ui://video-lab/pack-v1.html"
MIME = "text/html;profile=mcp-app"
VERSION = "2025-11-25"
LOCK = threading.RLock()
RUNS = {}
SLOTS = threading.BoundedSemaphore(3)
RUN = {"type":"string","pattern":"^[a-zA-Z0-9_-]{8,48}$"}
CODES = {"type":"array","items":{"type":"string","pattern":"^[A-Z2-9?]{4}$"},"minItems":1,"maxItems":20}


def tool(name, desc, **params):
    props = {"run": RUN, **params}
    return dict(name=name, description=desc, inputSchema=dict(type="object", properties=props,
                required=list(props), additionalProperties=False),
                annotations=dict(readOnlyHint=True, destructiveHint=False, openWorldHint=False))


FPS = dict(type="integer", enum=[5,10])
COUNT = dict(type="integer", minimum=2, maximum=10)
TOOLS = [
    tool("video_stream", "Capture two seconds of isolated test screen. Read each 4-character image code. Immediately use video_ack before END if possible.", fps=FPS),
    tool("video_ack", "Submit visible codes in sequence once. Never guess. For partial sequences use ???? for unseen frames.",codes=CODES),
    tool("video_monitor", "Open a live viewer BEFORE video_stream with same run. context=true also requests image updates to host.", context=dict(type="boolean")),
    tool("video_control", "Return a single isolated screen image in final result for comparison."),
    tool("video_burst", "Capture multiple isolated test frames at 5 or 10 FPS and return all PNG images in a single MCP tool result.", fps=FPS, count=COUNT),
    tool("video_pack", "Capture ten synthetic frames at 5 FPS, then show a widget that attaches them to the next turn in a single update. For live=true only open the widget, then call video_stream with the same run and fps=5 separately.",
         layout=dict(type="string", enum=["sheet","blocks"]), live=dict(type="boolean")),
]
TOOLS[2]["_meta"] = {"ui":{"resourceUri":URI},"openai/outputTemplate":URI}
TOOLS[-1]["_meta"] = {"ui":{"resourceUri":PACK_URI},"openai/outputTemplate":PACK_URI}
WIDGET = Path(__file__).with_name("monitor.html").read_text(encoding="utf8")

def elapsed(start):
    return round((time.perf_counter() - start) * 1000, 2)


def log(event, **data):
    with LOCK:
        with config.log.open("a", encoding="utf8") as out:
            print(json.dumps(dict(time=time.time(), event=event, **data)), file=out)


def image(png):
    return dict(type="image", mimeType="image/png", data=base64.b64encode(png).decode())


def capture(codes, fps=None):
    from playwright.sync_api import sync_playwright
    total = len(codes)
    with sync_playwright() as pw:
        b = pw.chromium.launch(channel="chrome", headless=True)
        try:
            p = b.new_page(viewport={"width":480,"height":180}, offline=True)
            p.set_content("""<body style="background:#092d40;color:white;font:bold 22px Consolas;margin:16px">
                VIDEO LAB &nbsp; / &nbsp; <span></span><center style="font-size:88px"></center>
                <div style="height:8px;background:#52dabb"></div></body>""")
            session = p.context.new_cdp_session(p)
            start = time.perf_counter()
            for i,code in enumerate(codes,1):
                if fps:
                    time.sleep(max(0, start+(i-1)/fps-time.perf_counter()))
                p.evaluate("""([n,c,t])=>{
                    document.querySelector("span").textContent="FRAME "+n+"/"+t;
                    document.querySelector("center").textContent=c;
                    document.querySelector("div").style.width=(n*100/t)+"%";
                }""",[i,code,total])
                yield dict(type="image", mimeType="image/png",
                           data=session.send("Page.captureScreenshot",{"format":"png"})["data"])
        finally:
            b.close()


def result(message, **extra):
    return dict(content=[dict(type="text", text=message)], **extra)


def validate(name, args):
    spec = next((t["inputSchema"] for t in TOOLS if t["name"] == name), None)
    if not spec or not isinstance(args, dict) or set(args) != set(spec["required"]):
        raise ValueError("Invalid tool or arguments")
    if not isinstance(args["run"], str) or not re.fullmatch(RUN["pattern"], args["run"]):
        raise ValueError("Invalid run ID")
    if "fps" in args and (type(args["fps"]) != int or args["fps"] not in (5,10)):
        raise ValueError()
    if "count" in args and (type(args["count"]) != int or not 2 <= args["count"] <= 10):
        raise ValueError("Invalid burst count")
    if "context" in args and type(args["context"]) != bool:
        raise ValueError()
    if name=="video_pack" and (type(args["live"]) != bool or args["layout"] not in ("sheet","blocks")):
        raise ValueError("Invalid packing options")
    if "codes" in args:
        codes = args["codes"]
        if not isinstance(codes, list) or not 1 <= len(codes) <= 20 or not all(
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
        info = dict(run=run, matched=sum(a==b for a,b in zip(s["codes"][:s["sent"]],codes)),correct=correct, beforeFinal=early, elapsedMs=now,
                    afterLastMs=round(now-s["last"], 2), arrivedBeforeEnd=s["stream"] and not s["closed"],
                    captureAndAckCalls=2)
        log("ack", **info, submitted=codes)
        return result(json.dumps(info), structuredContent=info)


def pack_meta(args, frames=None):
    base=config.origin+config.path
    run=args["run"]
    meta=dict(layout=args["layout"],receipt=base+"/receipt/"+run+"/"+args["layout"]+"/")
    if frames is None:
        meta["feed"]=base+"/view/"+run
    else:
        meta["frames"]=frames
    return meta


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

    def headers_sse(self):
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.send_header("Cache-Control","no-cache, no-transform")
        self.send_header("Access-Control-Allow-Origin","*")
        self.send_header("Access-Control-Allow-Headers","Accept, Content-Type, ngrok-skip-browser-warning")
        self.send_header("X-Accel-Buffering","no")
        self.end_headers()

    def do_OPTIONS(self):
        self.send_response(204)
        self.send_header("Access-Control-Allow-Origin","*")
        self.send_header("Access-Control-Allow-Methods","GET, POST, DELETE, OPTIONS")
        self.send_header("Access-Control-Allow-Headers","Accept, Content-Type, ngrok-skip-browser-warning")
        self.send_header("Access-Control-Max-Age","600")
        self.send_header("Content-Length","0")
        self.end_headers()

    def do_GET(self):
        raw_path = self.path.split("?", 1)[0]
        receipt = re.fullmatch(re.escape(config.path)+r"/receipt/([a-zA-Z0-9_-]{8,48})/(sheet|blocks)/(ok|error)",raw_path)
        if receipt:
            run, layout, status = receipt.groups()
            with LOCK:
                s=RUNS.get(run)
                if s and s["sent"]==10:
                    log("widget_reply",run=run,layout=layout,status=status,ms=elapsed(s["start"]),duringStream=s["stream"] and not s["closed"])
            self.send_response(204)
            self.send_header("Access-Control-Allow-Origin","*")
            self.send_header("Cache-Control","no-store")
            self.end_headers()
            return
        path = raw_path.removeprefix(config.path+"/view/")
        if path == raw_path or not re.fullmatch(RUN["pattern"],path):
            return self.reply(405)
        self.headers_sse()
        log("viewer",run=path)
        cursor = 0
        try:
            for tick in range(3600):
                with LOCK:
                    state = RUNS.get(path)
                    frames = state["frames"][cursor:] if state else []
                    done = state and state["closed"]
                for img in frames:
                    cursor += 1
                    self.event(dict(index=cursor,image=img))
                if done:
                    break
                if tick%100==0:
                    self.wfile.write(b": wait\n\n")
                    self.wfile.flush()
                time.sleep(.025)
            self.event({"end":True})
        except OSError:
            pass

    def do_DELETE(self):
        raw_path = self.path.split("?", 1)[0]
        if raw_path == config.path:
            return self.reply(204)
        return self.reply(405)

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
                            serverInfo=dict(name="AgentBridge Video Lab",version="0.1.0"))
                log("initialize", version=version, client=str(params.get("clientInfo",{}).get("name"))[:60])
            elif method == "ping":
                data = {}
            elif method == "tools/list":
                data = dict(tools=TOOLS)
            elif method == "resources/list":
                data = dict(resources=[dict(uri=u,name=name,mimeType=MIME) for u,name in [(URI,"Video Lab"),(PACK_URI,"Video Lab Pack")]])
            elif method == "resources/templates/list":
                data = dict(resourceTemplates=[])
            elif method == "resources/read" and params.get("uri") in (URI,PACK_URI):
                data = dict(contents=[dict(uri=params["uri"],mimeType=MIME,text=WIDGET,_meta={"ui":{"csp":{"connectDomains":[config.origin]}},"openai/widgetCSP":{"connect_domains":[config.origin],"resource_domains":[]}})])
            elif method == "tools/call":
                name, args = params["name"], params.get("arguments")
                validate(name, args)
                run = args["run"]
                token = params.get("_meta",{}).get("progressToken")
                log("call", name=name, run=run, hasToken=token is not None,
                    **{k:args[k] for k in ("layout","live","fps","count") if k in args})
                if name == "video_ack":
                    data = ack(run, args["codes"])
                elif name=="video_pack" and args["live"]:
                    data=result("Viewer ready. Wait for a separate stream request.",_meta=pack_meta(args))
                elif name == "video_monitor":
                    data = result("Viewer ready. Start video_stream for this run.",_meta={
                        "feed":config.origin+config.path+"/view/"+run,"context":args["context"]})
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
        stream = name == "video_stream"
        burst = name == "video_burst"
        pack = name == "video_pack"
        count = 10 if pack else (args["fps"]*2 if stream else (args["count"] if burst else 1))
        codes = ["".join(secrets.choice("ABCDEFGHJKLMNPQRSTUVWXYZ23456789") for _ in range(4)) for _ in range(count)]
        s = dict(run=run,start=time.perf_counter(),stream=stream,sent=0,closed=False,codes=codes,last=0,frames=[])
        with LOCK:
            for key in list(RUNS):
                if time.perf_counter()-RUNS[key]["start"] > 300:
                    del RUNS[key]
            if run in RUNS or len(RUNS)>=256:
                return self.reply(200,dict(jsonrpc="2.0",id=rid,result=result("Use a fresh run ID or wait",isError=True)))
            RUNS[run] = s
        envelope = dict(jsonrpc="2.0",id=rid)
        collected = []
        try:
            if stream:
                self.headers_sse()
                self.wfile.write(b": opening\n\n")
                self.wfile.flush()
            for i,img in enumerate(capture(codes,5 if pack else args.get("fps"))):
                captured=elapsed(s["start"])
                png=base64.b64decode(img["data"])
                folder=config.log.parent/"screens"/run
                folder.mkdir(parents=True,exist_ok=True)
                (folder/f"{i+1:02}.png").write_bytes(png)
                collected.append(img)
                with LOCK:
                    s["frames"].append(img)
                    s.update(sent=i+1,last=captured)
                    if stream and type(token) in (str,int):
                        p=dict(progressToken=token,progress=i+1,total=count+1,message=f"Frame {i+1}/{count}")
                        p["_meta"]={"video-lab.local/image":img}
                        self.event(dict(jsonrpc="2.0",method="notifications/progress",params=p))
                    log("frame",run=run,index=i+1,ms=s["last"],sha256=hashlib.sha256(png).hexdigest())
            if stream:
                time.sleep(config.hold)
            with LOCK:
                s["closed"]=True
                log("final",run=run,ms=elapsed(s["start"]),progress=count if stream and token is not None else 0)
            if stream:
                self.event(dict(**envelope,result=result("END" if token is not None else "END. No progressToken provided.")))
            elif pack:
                self.reply(200,dict(**envelope,result=result("Ten frames delivered to the widget. Wait for the next user turn.",_meta=pack_meta(args, collected))))
            elif burst:
                content=[dict(type="text",text=f"Captured {count} frames at {args['fps']} FPS in one tool result. Read all {count} four-character codes in order and call video_ack.")] + collected
                self.reply(200,dict(**envelope,result=dict(content=content)))
            else:
                content=[dict(type="text",text="Captured 1 static frame. Read the 4-character code in the image and call video_ack."), collected[0]]
                self.reply(200,dict(**envelope,result=dict(content=content)))
        except Exception as e:
            log("error",run=run,reason=str(e)[:160])
            failure=dict(**envelope,result=result("Capture or transport failed",isError=True))
            if stream:
                self.event(failure)
            else:
                self.reply(200,failure)
        finally:
            with LOCK:
                s["closed"]=True


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port",type=int,default=18774)
    ap.add_argument("--path",default="/mcp")
    ap.add_argument("--log",type=Path,default=Path("video-lab.jsonl"))
    ap.add_argument("--hold",type=float,default=16)
    ap.add_argument("--origin",default="http://127.0.0.1:18774")
    config=ap.parse_args()
    if not 0.2<=config.hold<=90 or not re.fullmatch(r"/[a-zA-Z0-9_/-]+",config.path):
        ap.error("Invalid timing or path")
    with ThreadingHTTPServer(("127.0.0.1",config.port),Lab) as server:
        log("start",pid=os.getpid(),port=config.port)
        server.serve_forever()


