"""Offline MCP Apps tests. No listener, ChatGPT, network or model ACK."""
import base64, io, json, secrets, sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from types import SimpleNamespace
from PIL import Image, ImageChops
from playwright.sync_api import sync_playwright
import video as v

root=Path(sys.argv[2]).resolve()
root.mkdir(parents=True,exist_ok=True)
v.config=SimpleNamespace(origin="https://offline.invalid",path="/mcp",log=root/"events.jsonl")
def decode(img):
    return Image.open(io.BytesIO(base64.b64decode(img["data"]))).convert("RGB")

class CaptureFixture:
    def reply(self,status,body):
        assert status==200
        self.data=body["result"]

def check(browser,layout,live):
    run="Offline"+secrets.token_hex(5)
    args=dict(run=run,layout=layout,live=live)
    v.validate("video_pack",args)
    fixture=CaptureFixture()
    v.log("call",name="video_pack",**args)
    with ThreadPoolExecutor(max_workers=1) as worker:
        worker.submit(v.Lab.run_trial,fixture,1,"video_pack",args,None).result()
    data=fixture.data
    assert not data.get("isError") and all(i["type"]=="text" for i in data["content"])
    imgs=data["_meta"]["frames"]
    assert len(imgs)==10
    start=v.RUNS[run]["start"]
    page=browser.new_page(offline=True)
    try:
        page.route("https://offline.invalid/host",lambda r:r.fulfill(content_type="text/html",
            body='<iframe width="560" height="620" sandbox="allow-scripts"></iframe>'))
        page.goto("https://offline.invalid/host")
        page.add_script_tag(path=sys.argv[1])
        page.evaluate("window.connected")
        page.locator("iframe").evaluate("(el,html)=>el.srcdoc=html",v.WIDGET)
        page.wait_for_function("window.ready",timeout=5000)
        frame=page.frames[1]
        # Feed and receipt are in-memory fixtures. Leave SSE open until the update arrives.
        frame.evaluate("""()=>{window.receipts=[];window.fetch=async url=>{
          if(url.includes('/receipt/')){receipts.push(url);return new Response(null,{status:204})}
          return new Response(new ReadableStream({start(c){window.writer=c}}))
        }}""")
        if live:
            data=v.result("Offline feed",_meta=v.pack_meta(args))
        page.evaluate("v=>window.deliver(v)",dict(args=args,data=data))
        if live:
            frame.wait_for_function("!!window.writer",timeout=3000)
            for n,img in enumerate(imgs,1):
                msg="event: message\ndata: "+json.dumps(dict(index=n,image=img))+"\n\n"
                frame.evaluate("s=>writer.enqueue(new TextEncoder().encode(s))",msg)
                if n==9:
                    assert page.evaluate("updates.length")==0
        frame.wait_for_function("receipts.length===1",timeout=8000)
        assert frame.evaluate("receipts[0].endsWith('/ok')")
        updates=page.evaluate("updates")
        assert len(updates)==1
        blocks=updates[0]
        if layout=="blocks":
            assert blocks==imgs
        else:
            assert len(blocks)==1
            sheet=decode(blocks[0])
            assert sheet.size==(980,940)
            sheet.save(root/(run+".png"))
            for i,img in enumerate(imgs):
                x,y=5+i%2*490,5+i//2*188
                assert ImageChops.difference(sheet.crop((x,y,x+480,y+180)),decode(img)).getbbox() is None
        row=dict(run=run,layout=layout,feedFixture=live,updates=len(updates),pngs=len(blocks),
                 verifiedFrames=10,elapsedToTestHostMs=v.elapsed(start),modelAck=None)
        v.log("offline_check",**row)
        print(json.dumps(row),flush=True)
    finally:
        page.close()

with sync_playwright() as pw:
    b=pw.chromium.launch(channel="chrome",headless=True)
    try:
        for live in (False,True):
            for layout in ("sheet","blocks"):
                check(b,layout,live)
    finally:
        b.close()
