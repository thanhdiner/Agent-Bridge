"""Diagnostic client. No OCR, no access to the server's expected codes."""
import argparse
import base64
import hashlib
import json
import time
import urllib.request
from pathlib import Path

ap = argparse.ArgumentParser()
ap.add_argument("kind",choices=["stream","text","ack","widget","observe","action","no_token"])
ap.add_argument("run")
ap.add_argument("codes",nargs="*")
ap.add_argument("--bridge",type=Path,help="Bundled MCP Apps SDK host")
ap.add_argument("--url", default="http://127.0.0.1:18763/mcp")
ap.add_argument("--out",type=Path,default=Path("evidence"))
args = ap.parse_args()
if not args.run.isascii() or not args.run.isalnum():
    ap.error("Use an alphanumeric ID")
root=args.out / args.run
root.mkdir(parents=True,exist_ok=True)
start=time.perf_counter()
count=0


def note(event, **values):
    row=dict(event=event, ms=round(1000*(time.perf_counter()-start),2), **values)
    with (root/"client.jsonl").open("a", encoding="utf8") as f:
        print(json.dumps(row),file=f)
    print(row, flush=True)


def post(method, params, rid=1):
    global count
    msg=dict(jsonrpc="2.0",method=method,params=params)
    if rid is not None:
        msg["id"]=rid
    if method=="tools/call":
        count+=1
        note("call",name=params["name"])
    req=urllib.request.Request(args.url,json.dumps(msg).encode(),headers={
        "Content-Type":"application/json","Accept":"application/json, text/event-stream",
        "MCP-Protocol-Version":"2025-11-25"})
    return urllib.request.urlopen(req,timeout=110)


def get_result(response):
    packet=json.load(response)
    if "error" in packet:
        raise RuntimeError(packet["error"])
    return packet["result"]


def save(i, block):
    assert block["type"]=="image" and block["mimeType"]=="image/png"
    png=base64.b64decode(block["data"], validate=True)
    assert png.startswith(b"\x89PNG")
    file=root/f"{i}.png"
    file.with_suffix(".tmp").write_bytes(png)
    file.with_suffix(".tmp").replace(file)
    note("received_image",index=i,sha256=hashlib.sha256(png).hexdigest())


def host():
    from playwright.sync_api import sync_playwright
    uri="ui://frame-lab/view.html"
    html=get_result(post("resources/read",{"uri":uri},2))["contents"][0]["text"]
    with sync_playwright() as pw:
        browser=pw.chromium.launch(channel="chrome",headless=True)
        try:
            page=browser.new_page(offline=True)
            page.route("**/*",lambda route:route.fulfill(content_type="text/html",body="""<body><iframe width="560" height="330" sandbox="allow-scripts"></iframe>
            <script>
            window.framesSeen=[];
            const child=document.querySelector("iframe").contentWindow;
            function send(data){child.postMessage({jsonrpc:"2.0",...data},"*")}
            addEventListener("message",e=>{
              if(e.source!==child)return;
              const {method,id,params}=e.data;
              if(method==="ui/initialize")send({id,result:{protocolVersion:params.protocolVersion,
                hostInfo:{name:"local-probe",version:"1"},hostCapabilities:{updateModelContext:{image:{}}},hostContext:{}}});
              if(method==="ui/notifications/initialized")window.ready=true;
              if(method==="ui/update-model-context"){
                window.framesSeen.push(params.content[0]);send({id,result:{}});
              }
            });
            </script>"""))
            page.goto("http://127.0.0.1:18763/test-host")
            if args.bridge:
                page.route("**/sdk-host",lambda route:route.fulfill(content_type="text/html",body='<iframe width="560" height="330" sandbox="allow-scripts"></iframe>'))
                page.goto("http://127.0.0.1:18763/sdk-host")
                page.on("pageerror",lambda e:print("host error",e))
                page.add_script_tag(path=args.bridge)
                page.evaluate("window.connected")
            page.locator("iframe").evaluate("(el,html)=>el.srcdoc=html",html)
            page.wait_for_function("window.ready===true",timeout=5000)
            note("host_ready")
            data=get_result(post("tools/call",dict(name="lab_widget",arguments={"run":args.run}),3))
            assert all(item["type"]=="text" for item in data["content"])
            if args.bridge:
                page.evaluate("arg=>window.deliver(arg)", {"run":args.run,"data":data})
            else:
                page.evaluate("r=>send({method:'ui/notifications/tool-result',params:r})",data)
            for i in range(3):
                if i:
                    page.frame_locator("iframe").get_by_role("button").click(timeout=3000)
                page.wait_for_function("n=>window.framesSeen.length===n",arg=i+1,timeout=5000)
                block=page.evaluate("window.framesSeen.at(-1)")
                assert block==data["_meta"]["frames"][i]
                save(i+1,block)
            page.locator("iframe").screenshot(path=root/"widget.png")
            note("local_host_complete",updates=3,toolCalls=count)
        finally:
            browser.close()


def main():
    init=get_result(post("initialize",dict(protocolVersion="2025-11-25",capabilities={},clientInfo={"name":"blind-probe","version":"1"})))
    assert init["protocolVersion"]=="2025-11-25"
    with post("notifications/initialized",{},None) as resp:
        assert resp.status==202
    if args.kind=="widget":
        return host()
    stream=args.kind in ["stream","text","no_token"]
    name="lab_stream" if stream else "lab_"+args.kind
    payload={"name":name, "arguments":{"run":args.run}}
    if stream:
        payload["arguments"]["mode"]="text" if args.kind=="text" else "image"
        if args.kind!="no_token":
            payload["_meta"]={"progressToken":"probe-"+args.run}
    if args.kind=="ack":
        payload["arguments"]["codes"]=args.codes
    with post("tools/call",payload,4) as resp:
        if args.kind=="no_token":
            result=get_result(resp)
            assert result["isError"]
            return note("no_progress",reason=result["content"][0]["text"],toolCalls=count)
        if stream:
            assert resp.headers.get_content_type()=="text/event-stream"
            seen=0
            final=False
            for line in resp:
                if not line.startswith(b"data:"):
                    continue
                event=json.loads(line[5:])
                if "result" in event:
                    assert event["id"]==4 and event["result"]=={"content":[{"type":"text","text":"END"}]}
                    assert seen==3 and not final
                    final=True
                    note("final",toolCalls=count,frames=seen)
                else:
                    assert event["method"]=="notifications/progress" and not final
                    p=event["params"]
                    seen+=1
                    assert p["progress"]==seen and p["progressToken"]==payload["_meta"]["progressToken"]
                    if args.kind=="text":
                        note("text_control",message=p["message"])
                    else:
                        save(seen,p["_meta"]["frame-lab.local/image"])
            assert final
        else:
            result=get_result(resp)
            if result.get("isError"):
                raise RuntimeError(result["content"])
            if args.kind=="ack":
                note("graded",**result["structuredContent"])
            else:
                assert len(result["content"])==(3 if args.kind=="observe" else 1)
                for i,b in enumerate(result["content"]):
                    save(i+1,b)
                note("final",toolCalls=count)

if __name__=="__main__":
    main()


