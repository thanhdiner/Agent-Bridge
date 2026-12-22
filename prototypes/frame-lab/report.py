"""Render a local HTML evidence sheet from captured lab logs (no network)."""
import base64
import html
import json
from pathlib import Path

def rows(path):
    return [json.loads(line) for line in path.read_text(encoding="utf-8-sig").splitlines() if line]

events=rows(Path("events.jsonl"))
sheet=["""<!doctype html><html lang="vi"><meta charset="utf-8"><title>DINER · AgentBridge Frame Lab</title>
<style>body{margin:36px auto;max-width:1000px;padding:0 20px;background:#f4f8fa;color:#102938;font:16px/1.55 system-ui}
h1{letter-spacing:-1px}h2{margin:0 0 8px;font-size:20px}section{background:white;padding:20px;border:1px solid #dbe4e8;border-radius:16px;margin:18px 0}
figure{margin:0;flex:1;max-width:325px}img{width:100%}div{display:flex;gap:10px}code,b{color:#027163}small{color:#52677a}
pre{font-size:13px;white-space:pre-wrap;overflow-wrap:anywhere}summary{cursor:pointer}</style>
<small>DINER &nbsp; / &nbsp; 20.12.2026 &nbsp; / &nbsp; 127.0.0.1:18763</small>
<h1>AgentBridge · Frame Lab</h1>
<p>Đo trên bản Windows riêng. Codex đọc PNG qua công cụ xem ảnh cục bộ, rồi gửi ACK bằng client kiểm thử độc lập. Không dùng OCR tự động. Chưa kiểm chứng GPT thường hay Live qua plugin ChatGPT.</p>
<p>Thời gian tính từ đầu mỗi tác vụ ở server. ACK gồm cả bước chuyển file ảnh và lượt gọi công cụ của Codex. Số lần gọi chỉ tính tools/call, gồm một lần kiểm đáp án nếu có.</p>"""]
names={"JSstream01":"TypeScript MCP 1.32.3 · SSE","ExeStream01":"Client đọc SSE trực tiếp · lần 1",
       "ExeStream02":"Client đọc SSE trực tiếp · lần 2","RealBridge01":"MCP Apps AppBridge 2.2.0 · 3 lần cập nhật",
       "ExeObserve01":"Observe · 3 ảnh trong kết quả cuối","ExeAction01":"Bấm Reveal · ảnh tự chụp",
       "TextControl01":"Đối chứng · cố ý gửi sai","LateControl01":"Đối chứng · trả lời sau END"}
for run,title in names.items():
    group=[e for e in events if e.get("run")==run]
    folder=Path("evidence")/run
    if not group: continue
    ack=next((e for e in group if e["event"]=="ack"),None)
    final=next(e for e in group if e["event"]=="final")
    calls=sum(e["event"]=="call" for e in group)
    sheet.append(f'<section><h2>{title}</h2><small>{run} · {calls} tools/call · Final {final["ms"]:,.2f} ms</small>')
    if ack:
        correct=ack["correct"]
        early=correct and ack["elapsedMs"]<final["ms"]
        assert early==ack["beforeFinal"]
        sheet.append(f'<p>ACK {ack["elapsedMs"]:,.2f} ms · đúng mã <b>{correct}</b> · đúng trước final <b>{early}</b></p><div>')
        for i,c in enumerate(ack["submitted"],1):
            p=folder/f"{i}.png"
            if p.exists():
                img=base64.b64encode(p.read_bytes()).decode()
                sheet.append(f'<figure><img src="data:image/png;base64,{img}"><figcaption>ACK · <code>{html.escape(c)}</code></figcaption></figure>')
        sheet.append("</div>")
    lines=group+rows(folder/"client.jsonl")
    sheet.append("<details><summary>Log server và client</summary><pre>"+html.escape("\n".join(map(json.dumps,lines)))+"</pre></details></section>")
sheet.append("<section><h2>Python MCP SDK · callback progress</h2><pre>"+html.escape(Path("sdk.log").read_text(encoding="utf-8-sig"))+"</pre></section></html>")
Path("report.html").write_text("\n".join(sheet),encoding="utf8")
