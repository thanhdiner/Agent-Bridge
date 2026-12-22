"""Local MCP Apps host check only. Does not emulate a model."""
import json, time, urllib.request, sys, threading
from pathlib import Path
from playwright.sync_api import sync_playwright

url="http://127.0.0.1:18774/mcp"
def rpc(method,params):
    raw=json.dumps(dict(jsonrpc="2.0",id=1,method=method,params=params)).encode()
    return urllib.request.urlopen(urllib.request.Request(url,raw,{"Content-Type":"application/json","Accept":"application/json, text/event-stream"}),timeout=60)

def check(pw,run,fps,context):
    browser=pw.chromium.launch(channel="chrome",headless=True)
    try:
        p=browser.new_page()
        p.route("**/sdk-host",lambda r:r.fulfill(content_type="text/html",body='<iframe width="560" height="330" sandbox="allow-scripts allow-same-origin"></iframe>'))
        p.goto("http://127.0.0.1:18774/sdk-host")
        p.on("console",lambda m:print(m.text[:200]) if m.type=="error" else None)
        p.on("pageerror",lambda m:print(m))
        p.on("requestfailed",lambda r:print(r.url,r.failure))
        p.add_script_tag(path=sys.argv[1])
        p.evaluate("window.connected")
        html=json.load(rpc("resources/read",dict(uri="ui://video-lab/view.html")))["result"]["contents"][0]["text"]
        p.locator("iframe").evaluate("(el,html)=>el.srcdoc=html",html)
        p.wait_for_function("window.ready===true",timeout=5000)
        data=json.load(rpc("tools/call",dict(name="video_monitor",arguments=dict(run=run,context=context))))["result"]
        p.evaluate("v=>window.deliver(v)",dict(run=run,data=data))
        frame=p.frames[1]
        frame.evaluate("""()=>{window.received=[];document.querySelector('img').onload=e=>received.push({data:e.target.src.split(',')[1],ms:performance.now()})}""")
        images=[]
        final=[]
        def stream():
            with rpc("tools/call",dict(name="video_stream",arguments=dict(run=run,fps=fps),_meta=dict(progressToken=12))) as r:
                for line in r:
                    if line.startswith(b"data: "):
                        m=json.loads(line[6:])
                        if "result" in m:
                            assert m["result"]["content"][0]["text"]=="END"
                            final.append(time.monotonic())
                        else:
                            images.append(m["params"]["_meta"]["video-lab.local/image"]["data"])
        t=threading.Thread(target=stream)
        t.start()
        frame.wait_for_function("n=>received.length>=n",arg=fps*2,timeout=8000)
        received=frame.evaluate("received")
        assert [i['data'] for i in received]==images
        if context:
            p.wait_for_function("n=>framesSeen.length===n",arg=fps*2,timeout=2500)
        seen=p.evaluate("framesSeen.map(x=>x.data)")
        assert seen==(images if context else [])
        before=time.monotonic()
        p.locator("iframe").screenshot(path=run+".png")
        t.join()
        assert final and final[0]>before
        print(json.dumps(dict(run=run,loaded=len(received),hostUpdates=len(seen),leadMs=round(1000*(final[0]-before)),fps=round((len(received)-1)*1000/(received[-1]["ms"]-received[0]["ms"]),2))))
    finally:
        browser.close()
with sync_playwright() as pw:
    check(pw,sys.argv[2]+"View",5,False)
    check(pw,sys.argv[2]+"Host",10,True)


